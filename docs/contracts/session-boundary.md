# Session Boundary Contract

## Default Boundary

Provider compact is an in-place context boundary. The same session row, external
identity, task claims, workflow state, and terminal ownership survive. Provider
`/clear` and `/new` create independent default sessions with no parent or handoff.
They release the old session's claims without completing its tasks and inherit no
persona, workflow, agent run, child-run lineage, or workspace binding. A spawned
CLI receiving `/clear` fully tears down instead, as described below.

`gobby-sessions:set_handoff` is the only operation that creates a recoverable handoff
marker. It accepts:

- required nonblank `current_state`;
- at least one nonblank `next_steps` entry;
- optional nonblank `what_was_accomplished`, `key_decisions`,
  `problems_encountered`, `what_didnt_work`, `blockers`, `notes`, and `references`
  entries;
- optional `found_work` entries of `{finding, disposition, ref}`, each held to the
  found-work ladder (`fixed` with a `#N` task this session or a descendant claimed
  or closed, `escalated` with the owner session ref, `filed-task` with a rung-3 `#N`
  task) and rendered under Notes.

`set_handoff` always compacts in place. It accepts no `clear_session` selector;
both obsolete selector values are rejected.

References are deduplicated in caller order. Rendered content is limited to 10,000
JSON-escaped characters, including formatting; oversized handoffs are rejected with
shorten-and-retry guidance before state mutation. Required feedback must be submitted
separately before calling `set_handoff` last.

Planning, review, and ongoing task work use `set_handoff` under context pressure.
After closing a task, a user-owned session can continue to another task in place,
compact when needed, or use `/clear` or `/new` for a fresh default session. No
continuation crosses a fresh-session boundary.

## Handoff Content And Incidental History

A handoff records current continuation state plus fresh reflections from the ending
context epoch. Current state, next steps, active decisions, blockers, and relevant
validation orient the successor. Carry forward earlier constraints only while they
affect the work; reference their authoritative task, design document, or Gobby memory.

What Was Accomplished records meaningful outcomes from this epoch. Problems
Encountered and What Didn't Work preserve concrete friction, including resolved
friction: the attempt, obstacle, and consequence or workaround. Agents need not infer
a general lesson. These observations support future daily friction synthesis.
Never copy earlier reflections into a new handoff: that inflates apparent recurrence.
Record another occurrence only when friction actually recurs. An unresolved blocker
may remain in continuation state without repeating its historical narrative. Existing
memory guidance applies independently; an observation need not become a memory.

Omit superseded intermediate test counts and historical run labels from the handoff
narrative unless needed to explain an active blocker, next action, or fresh friction
observation. Keep actionable failure diagnostics and distinguish completed
validation from acceptance work that is still required. A coordination wait is not
evidence that acceptance ran or passed.

All sections together must fit 10,000 JSON-escaped characters, measured as
`len(json.dumps(rendered_markdown))`, including generated formatting, escaping, and
enclosing quotes. Aim below approximately 5,000 encoded characters for ordinary
handoffs to leave headroom. Use readable sentences; remove low-value detail instead
of inventing shorthand. Leave optional fields empty when unneeded.

After pruning, necessary live detail may go in a session-scoped Markdown
working-context file in your agent workspace folder, not the checkout. Create or update it
while writes are permitted and include its path in `references`; keep immediate
orientation and next actions inline. Refresh current state in the file; never append epoch histories or move
discarded history and reflections into it. Prepare it before hard context-pressure
gates block writes; surface preservation conflicts before compaction rather than
bypassing permissions or truncating content. Existing task/session records and
transcripts retain history. This policy does not delete or rewrite historical records.

Task #21887 records the inclusion decision accepted on 2026-09-05. Its generated
recovery/combination examples and "Source Records" terminology predate the current
persisted-Markdown delivery contract. Today, `get_handoff()` returns authored content;
it does not regenerate or merge summaries. The policy guides authors and bounded
review, not a runtime telemetry filter or a guarantee of automatic semantic checking.
The historical cases and their expected treatment are documented in
[Creating And Reading Handoffs](../guides/sessions.md#creating-and-reading-handoffs).

No additional model calls or whole-session replays are required by this policy. An
audit-grade event ledger, source-position ordering, run-type classification, and
semantic verification are outside this contract. Generated archival-summary behavior
is unchanged.

## Persisted State

Authored payloads live in `session_handoffs`; `sessions.handoff_markdown` remains the
current rendered copy used by delivery and UI reads. Sections render in this order:

1. Current State
2. numbered Next Steps
3. optional What Was Accomplished
4. optional Key Decisions
5. optional Problems Encountered
6. optional What Didn’t Work
7. optional Blockers
8. optional Notes
9. optional References

Each content row stores the normalized field arrays, exact rendered Markdown, payload
version, authored timestamp, and SHA-256 of the exact UTF-8 Markdown. Successful
compact boundaries create one immutable `session_handoff_deliveries` receipt;
authorship alone is not delivery.

Feedback enters through `gobby-sessions:feedback`.
Each observation becomes one `session_feedback` row
with session, source, kind, evidence, impact, frequency, optional suggestion and
disposition, `reviewed=false`, and a UTC creation timestamp. `kind` is an enum
(`friction`, `bug`, `noise`, `surprise`, `missing-affordance`, `useful`, `other`);
`frequency` is `once`, `repeated`, or `always`; `disposition`, when present, is
`worked-around`, `filed-task`, `fixed`, `escalated`, or `noted`. `kind` `other`
requires `kind_other_label` (a short label naming the unlisted kind, rejected when
it restates a listed kind); every other kind forbids it. Empty feedback writes no
rows. A successful submission satisfies the epoch gate; it does not mark any
observation human-reviewed.
`source` must name a Gobby surface as `gobby-<server>:<tool>`;
`<surface>:<name>` where surface is `rule`, `hook`, `skill`, `workflow`, `agent`,
`pipeline`, `prompt`, `cli`, `binary`, `daemon`, `ui`, `docs`, or `config`; or a
repository path starting with `src/gobby/`, `crates/`, `web/src/`, or `docs/`.
Existing rows are unchanged.

An actionable Gobby defect follows the Found Work ladder. `fixed` requires a `#N`
task the observing session claimed and closed or still has claimed in progress.
`escalated` requires the active owner session reference after `send_message`.
`filed-task` is rung 3 only: the observing session created the referenced `#N` task,
it carries `needs-decision`, `needs-planning`, or `clean-window`, and its description explains why
rungs 1 and 2 do not apply. Unlabeled or unclaimed filings and every other defect
disposition are shirked found work; intake validation rejects invalid ladder claims,
the stop gate blocks unclaimed filings, and the nightly digest flags them.

The stop gate prompts unanswered in-scope sessions after completed work: a queued
task closure that no successful submission has covered. Submission alone satisfies
the stop gate; it never calls for a handoff. `set_handoff` separately checks
successful survey submission before staging, so a session that is handing off
submits feedback first, then calls `set_handoff` last. The context-pressure gate
permits feedback and its schema discovery. Merely receiving a survey prompt does not
satisfy the gate.
Daemon config `session_feedback.survey` is `gobby` (default; only exact
`projects.name == "gobby"`), `all` (every project), or `off` (prompts off).
Projects outside the Gobby repository receive gates only after an operator explicitly
selects `all`. The manual feedback tool remains callable from every repository, and
capture stays on the local machine; email and form delivery are outside this contract.
The computed flag `_gobby_feedback_survey_active` is injected per event; epoch
acknowledgment lives in `_gobby_feedback_epoch_submitted`. Only a context reset
re-arms it — SessionStart with source `clear` or `compact` (Grok PostCompact
evaluates those same `session_start(compact)` rules), or a `resume` carrying
`pending_context_reset`. Task closure
is not a context boundary, so one epoch is surveyed once however many tasks it
closes. A successful submission also records the pending closure identities in
`_gobby_feedback_surveyed_closures`, which context resets keep. A re-armed epoch whose
pending closures were all covered is not surveyed again, so a handoff compaction
cannot re-trigger the stop gate; a closure queued after the submission is surveyed
in a later epoch. The re-armed epoch flag still gates `set_handoff`.

Context-pressure enforcement reads live `context_handoff.*` config. Windows
strictly below `small_window_tokens` use `small_window_warn_ratio` and
`small_window_block_ratio`; windows at or above that cutoff and below
`extended_window_tokens`, plus unknown or invalid windows, use `warn_tokens` and
`block_tokens`; windows at or above the extended cutoff use `extended_warn_tokens`
and `extended_block_tokens`. Warnings repeat every turn and every
`warn_every_tool_calls` tool calls. Plan mode and pipelines are exempt.
At block pressure, handoff prerequisites and schema discovery remain callable. A
non-retryable missing terminal compaction path caps the epoch at warning pressure;
a background delivery failure remains blocked until `set_handoff` is retried.

`summary_markdown` remains the transcript-generated archival summary. It never doubles
as a live handoff.

## Staging And Compensation

Before provider dispatch, Gobby atomically stages:

- an immutable authored `session_handoffs` row;
- the replacement `handoff_markdown`;
- a pending compact handoff marker containing attempt and handoff record identity.

Synchronous and queued dispatch failures restore the previous handoff and the markers
that staging replaced. The authored `session_handoffs` row is kept, and the failed-attempt
marker records it as `failed_not_deliverable`, so `failed_attempt_id` can still read it. A
newer or delivered attempt is never overwritten by stale compensation.
For terminal sessions, `set_handoff` returns a staged-success result before any provider
input is sent. The normalized successful `after_tool` event persists the old-epoch tool
gate, atomically claims the attempt, and schedules one background delivery. Duplicate,
failed, and malformed completion events cannot claim an attempt. A delivery failure
restores the staged state and exposes guidance to retry `set_handoff`. Web-chat
compaction remains synchronous because it does not replace a terminal composer.

## Compact Path

Before compact staging, `set_handoff` validates bounded handoff content and checks
the separate feedback submission. A staging failure can be retried without
resubmitting feedback. `set_handoff` owns the composer: no composer state withholds
the interrupt, and after it compact dispatch wipes whatever the composer holds, an
operator draft or stuck continuation text included, and only then submits `/compact`.
The wipe is one blind pass that reads no frame, because every CLI redraws its screen
between releases and a frame that reads empty may be stale. Every CLI gets the same
pass: one Insert key (`ESC [ 2 ~`), then 128 (delete, ctrl+k) pairs and then 128
(backspace, ctrl+u) pairs. The Insert key comes first because Codex with Vim mode
enabled ignores all four erase keys while its composer rests in Normal mode, which is
where the compaction interrupt (Escape) leaves it, and still inserts typed text there.
Codex 0.171.0 binds plain Insert to `vim_normal.enter_insert`, so the key returns the
composer to Insert mode, where the pairs edit; its ordinary editor leaves Insert
unbound. ctrl+k kills
to the end of the logical line and ctrl+u to its start (Claude Code; Codex 0.171.0
binds them the same way). The single-character key removes the line break or one
character, which also dissolves a leading slash, and the kill removes the rest of
the line, so each pair removes at least one whole logical line of any length: the
pass clears up to 128 logical lines on each side of the cursor, wherever it sits. If
a seat's keymap rebinds or unbinds the line kills, the single-character keys alone
still clear 128 characters on each side. Beyond that bound text can survive and be
submitted with `/compact`. The erase is demonstrated on Codex 0.171.0 in its ordinary
editor; Vim Normal mode is proven by a live `set_handoff` on a Codex seat once the
Insert key is installed. On the other CLIs the line kills are assumed from their
readline-style editors, and the Insert key is assumed to edit nothing there. The
claim is limited to editor modes where delete, backspace, ctrl+k and ctrl+u have
their usual editing meaning. Not covered: a Vim sub-mode other than resting Normal
(a pending operator, a search, a visual selection), and a draft beyond 128 lines on
one side of the cursor. For example, when the turn has already settled the sender
sends no Escape, so a Vim search left open in the composer takes the Insert key as
query text, the first Backspace on the emptied query closes the search back to Normal
mode, and the draft survives and is submitted with `/compact`. Ctrl+C is never part
of the pass, because on an empty
Codex composer it exits the CLI. Each key re-reads seat ownership before it is
written, at roughly 10 ms a key, so the pass holds the composer lock for about 5
seconds (513 keys, computed from the measured ownership check).
Only a key that cannot be written fails the delivery, with
`error_code: "composer_not_clean"` and nothing typed. `/compact` is then typed once,
and a delivery that needed a wipe is never confirmed by a frame read: it stays
pending the provider's compact boundary (`submit_unverified`), which alone decides
it, including when surviving text went out with the command. Likewise, a command
whose frame after Enter is unreadable, shows other text, or still shows the command
once the Enter retries run out stays pending the boundary rather than failing: that
evidence is the screen's, not the provider's. The ledger keeps the typed command
meanwhile, so a retry presses Enter alone and never types it twice; that Enter also
submits whatever text survived the wipe. Wakes and the continuation pull keep
refusing operator drafts in code. `send_keys` text and Enter over an occupied or
unconfirmed composer are refused by a bundled rule that a definition's capability
can lift; its clear and interrupt keys pass.
A session whose recorded CLI process no longer owns its terminal gets no keys.
Ownership is re-read immediately before every compact key and text write,
so a CLI that exits during a settle wait, an interrupt
observation, or the submit ladder leaves its shell untouched. The
delivery settles with `error_code: "no_terminal_target"`, does not count toward
abandonment, and keeps the payload recoverable through `get_handoff(failed_attempt_id)`.
Codex receives a single interrupt press observed across the whole window, because a
Ctrl+C that lands on its idle composer escalates toward quitting the CLI.
Otherwise it interrupts the provider, clears its composer, submits `/compact` for
Claude, Codex, and Grok or `/compress` for Droid, and continues on the same
session row. Droid answers `/compress` with a confirm modal, and dispatch presses Enter
once the modal is on screen. Droid replaces its `droid exec` backend on `/compress` and
`/clear` under a stable TUI process, so hook enrichment records the TUI as the terminal
process identity used to match compact boundaries. Droid emits PreCompact only
for `/compress`, which starts a new provider session, and its native `trigger` reads
`auto` unless custom instructions were given, so the adapter normalizes it to `manual`
and the row waits for its successor as `awaiting_handoff`. If typing the continuation prompt fails, the prompt is queued as a
self-addressed message and the hook piggyback delivers it on the next turn. The continuation prompt instructs the agent to call `get_handoff()`. Compact
SessionStart handling — including Grok PostCompact, which evaluates the
`session_start(compact)` rules — resets context-epoch tracking and consumes only the
provider compact-identity marker; it leaves the `set_handoff` marker for retrieval.
PostCompact or SessionStart source=compact records the compact delivery receipt.
Submitting the command leaves delivery pending. The bounded delivery operation
checks for a fresh provider error or a missing boundary. For Claude, a missing
compact boundary fails without resubmitting the command; other providers may
resubmit the staged attempt with backoff. Exhaustion compensates the undelivered
attempt and exposes retry guidance. Compensation clears pending delivery markers
but retains the authored payload under an explicit `failed_not_deliverable`
attempt marker. The owner can read it only with `get_handoff(failed_attempt_id=...)`.
That read creates no receipt and cannot dispatch a held command. A new staged
attempt replaces the failed marker. An unconfirmed compact (`compact_unconfirmed`)
keeps its retry gate while a provider boundary within 20 minutes of authoring can
still reconcile it. Once that window closes without one, the daemon releases the gate
and the attempt's continuation marker, keeps the failed marker readable, writes no
receipt, types nothing, and wakes the seat once. Daemon startup re-owns that release
for every such gate a previous process left. A receipt prevents late failure compensation from
rolling back a confirmed boundary; `get_handoff()` can still retry the receipt
idempotently while consuming the marker.
A compact successor binds to a row of its exact terminal process that is
`awaiting_handoff`, or expired with a compact marker while still that process's newest
session. A newer session row in the process supersedes an older expired marker.
The bound row keeps its provider id when the successor reports a different one, except
when the successor's SessionStart names that id as `previous_session_id`: Droid
`/compress` continues in a new provider session, so the row moves to the new id and its
transcript.

Manual or automatic provider compaction without `set_handoff` has no pending marker, so
`get_handoff()` returns an empty result.

## Fresh Sessions And Legacy Retirement

Gobby never dispatches `/clear` as a handoff command. A user-owned CLI's `/clear`
or `/new` starts a fresh default session. Explicit fresh starts take precedence over
stale compact and clear markers. Delayed provider registration still waits for the
first prompt when required; a genuine compact keeps the existing row and claims.
Recovery and configured startup overrides cannot restore the old persona or workflow.
Repository safeguards remain. Default sessions bind independent scratch folders at
`$GOBBY_HOME/agents_workspaces/<registered-project-name>/default/session-<seq>/`.
Compaction and resume retain that folder; `/clear` and `/new` create a new one.
Default scratch guidance and temp-write enforcement carry no runbook tag.
Ephemeral definitions also use session folders. Definitions with `persistent_workspace`
retain sessionless `current/` and archived `history/session-<seq>/` directories.
Persistence follows the stored definition flag, independently of process lifetime.
Project UUIDs remain internal identifiers and never name workspace directories.

Spawned CLIs must never be sent `/clear`. If one receives it, Gobby cancels its run,
releases claims, notifies its parent, and fully tears down the CLI, terminal, sandbox,
and owned resources. It never completes the task or creates a successor.

Startup and handoff reads retire legacy pending clear attempts and disarm their
delivery, pull, and turn gates. They never replay commands or issue new clear receipts.
Historical authored handoffs and existing receipts remain readable; storage changes
remain expand-only during the port.

## Pull-Only Recovery

No-argument `get_handoff()` checks only the caller row for an in-place compact marker.

A successful read atomically removes the pending marker and returns persisted Markdown.
Subsequent reads are empty. Missing, expired, malformed, or manually created boundaries
fail open to the same empty result. A consumed handoff whose `found_work` carries an
entry not marked `fixed` arms the reading session's found-work gate, on the compact
row. No skill tier rides the handoff: the session-start
reset empties the loaded-skills and completed-reference ledgers and the rule gates demand each skill again at its
first use.
The persisted Markdown remains available to UI/API session reads.
`get_handoff(failed_attempt_id=...)` is an explicit owner-only read of the most
recent failed attempt. It returns authored content marked `failed_not_deliverable`,
without a delivery receipt or pending marker. It cannot make a failed attempt
eligible for automatic delivery. `get_handoff(agent_run_id=...)` separately reads
a child's final handoff for its original parent. That `agent_end`
handoff is parent-facing by design: its delivery continuation is the parent session,
no automatic path delivers it, and the ending child cannot read it back through this call.

No handoff content is injected through provider `additionalContext`; no bounded copy,
summary pointer, stale-tail merge, or latest-project fallback participates in delivery.
Turn-start bootstrap loads (`gobby:references/skills/loading.md`,
`gobby:references/memory/overview.md`, `brevity`, `restraint`) wait until
`get_handoff()` consumes the pending marker so Grok first-tool briefings cannot
run those reloads ahead of the pull.

## Titles

Sessions store no title (#25485). Labels are derived from the session ref, the agent
definition, the claimed task, and the status line. The `set_title` tool and the
`POST /api/sessions/{session_id}/rename` route are removed. Fresh sessions and
closed claims recompute their labels from the same inputs. Spawn pane titles use
the definition display label; see [seat titles](seat-titles.md).

## Archival Summaries And Memory

For a historical expired session, the newest validated handoff with an existing clear delivery receipt is
the archival narrative without an LLM call. Deterministic sections append Active Task,
task-linked or transcript-explicit Commits, session-attributed Files Changed, and exact
bounded Unresolved Errors with retrieval IDs. Evidence lookup failures leave that section
empty and do not discard the handoff. The summary is `agent_authored`; regeneration is a
no-op only while the current summary still matches the handoff's immutable source hash
and rendered markdown.

Staged, compact-only, malformed, imported-without-receipt, and absent handoffs retain the
full-transcript/LLM fallback. Missing transcripts may therefore still leave
`summary_markdown` empty. Rolling digest state, digest watermarks, delta summaries, and
digest-derived titles do not exist.
