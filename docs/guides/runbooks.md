# Runbooks

The fleet runs in three parts. Admin is the operator's Orchestrator and
Assistant seats. Support is one tab of standing seats that carry releases,
triage, the operational digest, stalled-session recovery and task
consolidation. Each code task gets its own DevTeam, which ends when the task
closes. This guide covers how each part starts and where its seats report.
[Pipelines](pipelines.md#runbooks) owns the runbook mechanics: the seat guard,
restart adoption, failed runs and stopping a seat.

## Start Admin

Admin is not a runbook. Activate its definition in an operator-opened pane:

```text
/gobby agents orchestrator        Claude, Grok, Droid and AGY
$gobby agents orchestrator        Codex
```

The typing pane becomes the Orchestrator. The Orchestrator then spawns the
Assistant into its sandbox, so no Assistant pane is opened by hand and there is
no `/gobby assistant` command.

The router calls `gobby-agents:apply_agent_definition` for the current session
and opens no second pane. Eligible definitions are enabled, support the persona
surface and require no pipeline. Invalid names return eligible choices without
changing the session. `/gobby persona <name>` applies only a persona overlay.

## Message routing

```mermaid
flowchart LR
  Op[Operator] <--> A[Assistant]
  A <--> O[Orchestrator]
  T[Triage] -- digest --> O
  S[Support seats] --> T
  DM[Dev Team Lead] --> T
  Team[DevTeam seats] --> DM
```

Only the Assistant and Triage message the Orchestrator. The daemon refuses any
other seat's direct send with `message_recipient_not_allowed`, and project or
global fanout withholds the Orchestrator. Triage sends one queued digest every
five minutes, and forwards a blocker that stops a team, or anything from the
operator, at once. DevTeam seats report to their Dev Team Lead, which reports to
Triage. See [agents](agents.md#seats) for each seat's role.

## Launch Support

The Orchestrator launches the `support` runbook into one Support tab in the
shared checkout. It holds the Release Manager, Triage, Archivist, Security
Auditor, Recovery Steward and Consolidator.

Triage goes first, because the other seats report to it:

```bash
gobby pipelines run support -i workspace=<workspace> -i project_path=<checkout> \
  -i seats=triage -i report_to=<Orchestrator ref>
gobby pipelines run support -i workspace=<workspace> -i project_path=<checkout> \
  -i report_to=<Triage ref>
```

Pass no model inputs: each seat's model comes from the project policy's
`agent_model_defaults` entry, or from its definition when the policy names none.
The guard skips each seat whose agent already runs live in the project on this machine,
so the second run launches only the missing seats, and a later re-run fills
gaps without duplicating a seat. Relaunch a missing Triage first the same way.

## Launch a DevTeam

Run the single dev-team pipeline for either a task or epic with task, workspace,
project_path and report_to. Seat models come from the project policy's `agent_model_defaults`
map, or from each definition, unless a `<seat>_model` input overrides them. It launches the
requested seats among developer, code-reviewer and dev-team-lead in Dev Team - #N. The pair
works in the task's worktree, reusing the one linked to the task or creating branch
task-<seq>; the lead stays in project_path and edits no implementation. The bundled file is
dev-team.yaml; there is no separate epic pipeline.

The developer holds the task's claim; the lead takes it with hand_off_task_claim to
validate, land and close, and hands it back for a fix. Each attestation validates against
task.validation_criteria with a per-criterion [{criterion, met, how}] list, and results
follow each kind's allowed_results and guidance.

The lead checks attestations and security, lands, validates the integrated SHA
after landing, records closing and closes. Developers and reviewers never land,
merge, close or delete worktrees. The lead deletes only clean merged worktrees
after associated seats end, without force. Superseded evidence remains in history.

For a leaf under an epic, run dev-team without dev-team-lead and introduce the leaf's
seats to the epic's lead yourself. The epic lead lands each leaf into the epic branch
under clean-tree coordination, validates, closes it and removes the clean child tree,
and performs base merges. Final review is independent of all descendant code/test
authors and binds the candidate and subtree_revision.

A run launches every requested seat and never adopts a live seat, so relaunch only the
missing seats with `seats`; a seat from an earlier run learns of later seats from
report_to. Report through the configured report target and use durable waits.

## Launch planning

The Orchestrator launches `plan-team` with `task`, `workspace`, `project_path`,
`seats` and `report_to=<Triage ref>`. The Plan Writer opens the `Plan Team - #<task>`
tab, the Plan Adversary and Plan Advocate split beside it, the `plan-team-lead` splits
last, and `seat_pane` adds seats to an existing pane.
When `task` has no open planning child, the runbook creates one under it, and the
Plan Writer claims that child before writing `.gobby/plans/task-<seq>.md`. Each seat's
prompt names the task, the plan path and its teammates' session refs, and the lead's
launch prompt names every team seat, launched or already live. The runbook then sends each
team seat its lead's session ref and its teammates' refs, so the seats report to the lead;
a live lead gets the team's refs in a message. A partial rerun reconnects the whole roster.
Until that connect message, the seats report to `report_to`. The lead relays the exchange and delivers the reviewed plan,
its stamped plan and open objections to `report_to`, which Triage digests.

The operator can launch the four-seat `plan-team` runbook directly:
`gobby pipelines run plan-team -i workspace=<name> -i task=<#N> -i project_path=<path> -i report_to=<ref> -i seats=<names>`.

_Last verified: 2026-10-23_
