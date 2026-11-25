# Terminal diagnostics and control

Load when inspecting a terminal prompt, sending deliberate terminal input,
releasing a held composer, or explicitly terminating a daemon-tracked terminal.
Fetch the applicable `gobby-sessions:capture_output`, `send_keys`,
`release_composer`, or `terminate_terminal` schema. For cross-session messages,
use `gobby-agents:send_message` instead.

Capture once to inspect a permission prompt, trust dialog, or stalled terminal.
Use the native gterm runtime, with transcript-tail fallback for capture.
Inspect `via` and truncation metadata when present: a
transcript tail is not proof of a live terminal screen. Missing pane/transcript
errors require restoring the actual runtime or using transcript diagnostics.

`send_keys` requires current caller context. The `no-send-keys` rule (default tag)
withholds it from every definition except the Orchestrator, which carries the
`send_keys` capability; the operator's own unspawned terminal stays exempt.
`capture_output` is not withheld by that rule. The `no-send-wake` rule (default tag)
does the same for `send_wake`, which types one fixed line; only the Assistant
holds its `send_wake` capability. Before any key is written,
the target must show an idle agent CLI composer: a bare shell, an empty or dead
terminal, a session with no live agent CLI, a draft or held composer, and a
credential prompt are refused, and undeterminable state fails closed. A native
terminal without a recorded process group is refused as unconfirmed.
The selected `block-cross-project-send-keys` rule restricts targets to the caller,
its project, or its ancestor/descendant tree, and `block-web-chat-send-keys`
blocks `send_keys`, `send_wake` and `capture_output` for web-chat callers, and
`send_wake` also applies the target's `message_sender_capabilities` admission. Seat guidance permits stalled-session
resume only, never steering. No seat may enter credentials or type into a password
or credential prompt. These permissions do not authorize answering a user's approval dialog.
Use the session target intentionally; do not use raw terminal input to evade a refusal.

Literal input defaults to true. Trailing newlines request one Enter after paste;
nonliteral input selects native named keys such as `enter` or `ctrl_c`. A `/fast` first
token is refused: ask the user to run the provider speed toggle. Managed writes
can be indeterminate; inspect the resulting state before risking duplicate input.

Automatic writes (wakes, continuations, watchdog reprompts) type only into a
composer the input ledger reads empty. `set_handoff` compaction and `/clear` are
the exception: the handoff owns the composer, so it wipes whatever is there,
including an operator draft, before it types the command. The wipe is one blind
pass that reads no frame, the same on every CLI: one Insert key, which returns a
Codex composer in Vim Normal mode to Insert mode, then 128 (delete, ctrl+k) pairs
then 128 (backspace, ctrl+u) pairs, which clears up to 128 logical lines of any
length on each side of the cursor (128 characters a side if a keymap rebinds the
line kills), never with Ctrl+C. Longer text can survive and go out with the command,
and so can text in a Vim sub-mode other than resting Normal (pending operator,
search, visual). The erase is demonstrated on Codex 0.171.0 in its ordinary editor,
and in Vim Normal mode by a live `set_handoff` once the Insert key is installed; on
other CLIs it is assumed from their readline-style editors. The claim covers only
editor modes where delete, backspace, Ctrl+K and Ctrl+U keep their usual editing
meaning.
The command is typed once; only a key that cannot be written fails the delivery,
with `composer_not_clean` and nothing typed. A delivery that needed a wipe stays
pending the provider's compact boundary (`submit_unverified`), never confirmed by a
frame read. `release_composer` takes another
session's reference and starts its live terminal clean in that ledger. Call it
only after `capture_output` shows no draft and no provider menu: a seat spawned
before the ledger existed reads unknown until released, and a usage-limit stop
holds the composer until a prompt is submitted in the pane or a release. A
session cannot release its own composer. Operators can use
`POST /api/sessions/{session_id}/release-composer`, which refuses a request whose
`X-Gobby-Session-Id` is the target.

`terminate_terminal` accepts a terminal ID or root-session reference. It applies
the caller's project and session-tree scope before using the terminal row's
native host identity, then marks the row exited synchronously. `close_pane`,
`close_tab`, and `close_workspace` kill every terminal in the closed placement,
including adopted terminals, under the same target-scope authorization. Quitting
gclient preserves terminals and workspace state. Managed-agent termination remains a
separate lifecycle operation with capture requirements.

For waiting on output, load the waits topic and
use the run-based primitive rather than repeating snapshots.

Before a directed seat pause, such as a CLI update, a root terminal operator calls
`hold_session_claims(session_id, reason)` on a same-machine seat so the claim
sweep does not treat the seat's exit as a death. The hold survives status writes
and clears when revival proves the seat resumed, on `release_session_claims_hold`,
or at the returned `expires_at` (the revival horizon). Nothing places it
implicitly. Only the placing session may renew or release a live hold, generic
`set_variable` cannot write the marker, and expired-session cleanup keeps it
until it lapses.

Guide: [Terminal tools](../../../../../../../../docs/guides/sessions.md#terminal-tools).

_Version: 3.3.3_

_Last verified: 2026-11-23_
