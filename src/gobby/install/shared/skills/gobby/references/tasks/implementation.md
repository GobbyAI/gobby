# Implement and verify claimed work

Load before editing task-owned files, handling found work, or preparing validation.
Read `get_task(brief=false)` and applicable required instruction references first.
Dirty paths you did not change are not yours. Ask their owner to commit with
`gobby-agents:send_message`.

Keep one deliverable's implementation substeps in the CLI's native tracker when it
offers one, otherwise in your working plan.
Inspect current changes before edits and preserve foreign work. Name the test
level and smallest complete verification scope before implementation. Run focused
tests for behavior changes; the full pytest suite requires an explicit request.
Use isolated fixtures or temporary daemons, never the user's live state.
Check production file line counts before edits: hand-maintained source must stay
below 1,000 lines. Load standalone `decompose-monolith` for threshold-crossing
work and complete that decomposition within this task; do not defer it.

For TDD-required tasks, load standalone `test-driven-development` before edits.
Preserve red, minimal green, refactor/final-green, exact command, and applicable
test-audit evidence. The reviewer judges the sequence and the tests themselves.
For development obligations use `$gobby development`.

## Shell writes and ownership

Modify repository files only through Edit/Write or statically classified shell
writes with resolved targets, such as literal-path redirections or `sed -i`.
`block-unresolved-scope-shell-write` refuses shell writes whose target scope
cannot be resolved; use Edit/Write when that happens.

An interpreter script, such as `uv run python <script.py>`, can write any file, so its
writes cannot be named from the command text. Gobby attributes them by the checkout the
call ran in:

- In a linked task worktree that a claimed task sanctions for your session, every path
  the Bash call made dirty, changed, or deleted belongs to your session. This covers
  writes by a script, a formatter, or a literal write, including deleting a clean tracked
  file. A failed call keeps the changes it made. You may then Edit, `git restore`,
  `git checkout --`, or `rm` those paths like any file you wrote. A background call is
  attributed when its completion notice arrives in your transcript: a task-notification row
  whose task-id, tool-use-id and output file all match that call. Whatever its output
  shows, no clock settles it. Until the notice arrives its paths stay unattributed. If its
  output file is gone, its paths stay foreign.
- If another session's call overlapped yours in the same worktree and changed a path,
  that path stays foreign to every session, including yours, while any Bash call in that
  worktree is still in flight. This holds even when your task already owns the path: an
  overlapping rewrite of it is refused too. A structured Edit or Write in flight counts as
  overlap for a Bash call, so a Bash call that overlaps it does not attribute the paths it
  changed. A background call stays in flight until its completion notice arrives, even when
  its output shows an exit line. The one other settle is a graceful end of its owner
  session (exit, logout, or prompt-input exit): the owner's job processes are stopped, and
  the call settles only once that job tree is empty. Any other end, such as a clear,
  compact, resume, idle, or crash, leaves the call in flight until an operator releases
  its paths with `gobby sessions approve-dirty-paths --reason`. Once no Bash call in the worktree
  is in flight, edit the path with the native Edit or Write tool: that edit reclaims it for
  your session. A Bash write to the path does not reclaim it.
- In the main or a shared checkout, script writes stay unattributed and nothing changes.
  `block-cross-session-foreign-dirty-edit` refuses later edits to those paths with the
  reason "no live session owns it".

Session transcripts are not repository files: Edit, Write and redirected shell writes into any session transcript are refused, including your own, because a forged notice row would settle a background call before its job finished.

An unowned path is not routine recovery. Do not revert it or approve it to clear an
edit lock. Send Triage the path and the command that wrote it with
`gobby-agents:send_message`, then redo the intended change with Edit/Write once the path
is clear. Agents do not approve dirty paths, and `block-dirty-path-approval-cli` keeps
the operator-only approval command away from every seat.

## Findings and final validation

Every encountered defect, warning, or failed check becomes work in this session:

1. Fix and verify it inside the current task, tracking it with the other substeps,
   and name it in the close summary.
2. If its files or work belong to another active session, send that owner the
   command, diagnostics, paths, and impact through `gobby-agents:send_message`.
   Spawned agents route owner handoffs through `send_message(target="parent")`.
   Preserve their files and prove the failure is confined with a passing scoped run.
   When you filed an open, unclaimed task for another session to own, record the
   handoff with `delegate_task(task_id, delegated_to_session_ref, reason)`. The
   workflow engine excludes it from unclaimed findings while the receiving
   session is live. It counts again if that session ends before anyone claims
   the task. The filer can delegate;
   after the filer ends, only the current live receiver can transfer it to another
   live session. Neither can delegate to itself.
3. Only a genuine decision, necessary planning pass, or broad clean window permits
   filing `needs-decision`, `needs-planning`, or `clean-window`, with the reason
   in the description. Filing alone does not finish found work.

Restarts and rebuilds are coordination within the fix, not deferral reasons.
Enhancement ideas without broken behavior may be recorded as ideas normally.

Run final validation after every final edit and formatting change. Follow an
ongoing command to definitive exit. Record the commands and results for independent
review; the [close invariants](closing.md) are checked separately. A later edit makes
prior evidence stale; committing does not.

Guides: [Git and Validation](../../../../../../../../docs/guides/tasks.md#git-and-validation),
[Tests-first Development](../../../../../../../../docs/guides/tdd-enforcement.md).

_Version: 1.2.1_

_Last verified: 2026-11-06_
