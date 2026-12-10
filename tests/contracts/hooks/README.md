# Hook ingress sequences

`manifest.json` pins the Python checkout for these fixtures. Replay the Python sequences with `tests/contracts/test_hook_ingress_sequences.py` on the isolated test hub. The HTTP client calls the ASGI app in-process. Each case uses temporary spool files, fixture envelopes, and synthetic rule and machine names. The observations contain HTTP status and body. Cases with a synthetic adapter also record cumulative adapter calls.

`execute_markers` checks machine refusal, initial execution, stored-response replay, the three conflict replies, and the STOP replay boundaries. Its clock and marker history are supplied by the fixture. It distinguishes reaching the adapter from returning a stored response even when both return the same body.

`retry_classes` records the 503 replies that ask ghook to redeliver: preflight timeout, adapter timeout, the two ingress backpressure reasons, and an absent hook manager. A synthetic adapter raises each class.

`corrected_outcomes` holds the D18 rows from `docs/port/record.md`. Each row records Python's outcome under `python` and the native refusal under `native`: a missing hub machine ID, a remote machine ID that is not a UUID, and a `hook_type` that is not a string.

`rule_outcomes`, `rule_pass_failures` and `delivery_receipts` run a real hook manager and the Claude adapter over a cloned hub database. The rules are synthetic. `rule_outcomes` also records `codex_denial`: the same denial rule answering a Codex PreToolUse through the Codex adapter, after a Codex SessionStart. The rule-pass failures inject one fault each: a tool-state evaluation error, a rule pass that outlasts its deadline, a session-state load failure on STOP, and a claimed-task reconciliation failure on STOP. The platform session ID in Gobby's session context is created on each run, so it is recorded as `<session>`. The rule rows record an attached receipt as `<receipt>`, because whether an earlier receipt is carried forward depends on the 15-second redelivery grace. The receipt case acknowledges SessionStart's receipt first and keeps every receipt field except the random ID. It writes ghook's acknowledgement into the inbox and records the receipt state after the next delivery sweeps it.

`webhook_blocking` runs the same route with one blocking webhook endpoint for `before_tool` and the real HTTP client, against a loopback listener that counts requests. Each row records the PreToolUse body and the listener's attempt count: a fail-closed and a fail-open endpoint whose 503 replies exhaust two retries, and an endpoint that allows with a reason. A prompt delivery runs first, so the PreToolUse delivery is not the session's first contact.

`materialization_passes` records the event type of each rule pass, in order, for a CLI-startup SessionStart, the first delivery after it, and a later delivery. The first delivery materializes the deferred session, which runs a synthetic `session_start` pass before the delivery's own pass.

`retired_rows.json` lists the adapter and pipeline rows that ruling 44 retired (`docs/port/rulings.md`). They remain historical Python recordings, and no native replay asserts them.

`crates/gdaemon/tests/hooks_ingress.rs` replays the rows that resolve before the adapter runs against the native front door.
