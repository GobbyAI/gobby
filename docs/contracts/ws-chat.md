# Web chat wire and runtime contract

CHAT-2 owns live web chat. Its WebSocket handlers and HTTP routes consume the
shared conversation store from CHAT-1. This contract records the Python wire
before activation and identifies the native ports governed by the
[CHAT-2 map entry](../port/map-v2.md#chat-2-chat-2-ws-chat-runtime-web-chat-and-acp-sessions-single-owner).

## WebSocket dispatch

Clients send JSON objects with a string `type`. The welcome frame
`connection_established` has `client_id`, `user_id`, `latency` and
`conversation_ids`. A project-confined browser receives an empty conversation
list. The unrestricted path rebroadcasts pending interactions after welcome.
For confined callers, dispatch checks the browser message allowlist and verifies
the requested project and session selectors against the bound claims before
calling a chat handler. A refused message gets `error` with
`message: Browser message refused`. Implicit project selection uses the claim.
[Python server](../../src/gobby/servers/websocket/server.py#L386)
[Dispatch](../../src/gobby/servers/websocket/server.py#L498)

| Type | Client fields and handler outcome |
| --- | --- |
| `ask_user_response` | `conversation_id`, `tool_call_id`, `answers` (default `{}`). Resolve the matching pending question and notify the lifecycle on success. Unknown conversation or unmatched question returns without a frame. [Handler](../../src/gobby/servers/websocket/chat/_interaction_responses.py#L29) |
| `attach_to_session` | `session_id` is required. Look up the observed session, check caller scope and whether it can be observed, and return `attach_to_session_result` with session identity, status, observation and proxy flags, usage and message data. [Handler](../../src/gobby/servers/websocket/handlers/session_observe_proxy.py#L83) |
| `chat_message` | `content` (default empty), `content_blocks`, `attachments`, `conversation_id` (server UUID when absent or falsy), `request_id` (default empty), `message_id`, `project_id`, `provider`, `model`, `reasoning_effort`, `tts_enabled` and `inject_context`. Normalize content and context, validate the provider and bind eligible prepared attachments before starting a cancellable turn. Use a conversation lock to serialize creation and replace the prior active stream on that conversation. [Ingress](../../src/gobby/servers/websocket/chat/_message_ingress.py#L66) |
| `clear_chat` | `conversation_id`. Cancel the active turn, clear the conversation state and stored history, and clean up associated attachments. Reply with `chat_cleared` and the conversation ID. [Handler](../../src/gobby/servers/websocket/handlers/session_lifecycle.py#L75) |
| `continue_in_chat` | Required `source_session_id`. Optional `conversation_id`, `project_id`, `provider`, `model`, `reasoning_effort` and `chat_mode`. Resolve and release the source, register or reuse the web session and return `session_continued` with source and destination identities, session state and resume details. Check machine ownership before terminating any source agent. [Handler](../../src/gobby/servers/websocket/handlers/session_observe_continue.py#L137) |
| `delete_chat` | Required `conversation_id`. Tear down runtime state and expire the live session's durable row, or use optional `session_id` when the runtime has no row. Python preserves stored messages. Both recorded variants reply `chat_deleted` with the conversation ID. [Handler](../../src/gobby/servers/websocket/handlers/session_lifecycle.py#L156) |
| `detach_from_session` | Required `session_id`. Remove the observation binding and reply `detach_from_session_result` with that ID. [Handler](../../src/gobby/servers/websocket/handlers/session_observe_proxy.py#L365) |
| `heartbeat` | `conversation_id`. A live conversation refreshes last activity and associates the client with its conversation and project. The handler sends no reply. [Handler](../../src/gobby/servers/websocket/chat/_interaction_responses.py#L104) |
| `plan_approval_response` | `conversation_id`, optional `target_session_id` for the attached-session path, `tool_call_id`, `decision`, optional `option_id` and `feedback` for revision. A non-string target returns `INVALID_TARGET_SESSION_ID`. A missing pending plan has no direct reply. A live decision may change mode, release a gate, continue a managed turn or send user feedback, depending on its pending-plan source. [Handler](../../src/gobby/servers/websocket/handlers/plan_approval.py#L455) |
| `send_to_cli_session` | Required `session_id` and nonempty `content` or `attachments`. `content`, when supplied, must be a string. Optional `client_message_id` is echoed. Validate the target and attachments before queuing or delivering to the CLI. The captured reply contains `session_id`, `message_id`, `client_message_id`, `status`, `delivered` and `delivery_method`. [Handler](../../src/gobby/servers/websocket/handlers/session_observe_proxy.py#L213) |
| `set_agent` | `agent_name` plus `conversation_id` or `target_session_id`. Resolve and validate the requested agent for that binding. The conversation reply is `agent_changed` with `conversation_id` and `agent_name`. [Handler](../../src/gobby/servers/websocket/handlers/session_config.py#L546) |
| `set_mode` | `mode` (default `bypass`), `conversation_id` or `target_session_id`. Validate the requested mode, update the binding or apply it to the live provider. The valid idle case has no inline frame. A live change may publish `mode_changed`. [Handler](../../src/gobby/servers/websocket/handlers/session_config.py#L280) |
| `set_project` | Required `conversation_id` and `project_id`. Switch the project selection and reply `project_switched` with `conversation_id`, `old_project_id` and `new_project_id`. [Handler](../../src/gobby/servers/websocket/handlers/session_config.py#L364) |
| `set_provider` | `conversation_id` and `provider` in `agy`, `claude`, `codex`, `droid` or `grok`. Update the selected provider and reply `provider_switched` with `conversation_id`, `provider` and `old_provider`. [Handler](../../src/gobby/servers/websocket/handlers/session_config.py#L658) |
| `set_worktree` | Required `conversation_id` and one of `worktree_path` or `worktree_id`. Resolve the worktree and reply `worktree_switched` with `conversation_id`, `worktree_path` and `new_branch`. [Handler](../../src/gobby/servers/websocket/handlers/session_config.py#L446) |
| `stop_chat` | Optional `conversation_id`. Cancel that turn and emit lifecycle `INTERRUPT` with `reason: user_stop`. The Python fallback with no ID iterates tracked active turns. It sends no inline acknowledgment. An interrupted stream may send its terminal frame independently. [Handler](../../src/gobby/servers/websocket/handlers/session_lifecycle.py#L44) |
| `tool_approval_response` | `conversation_id`, `tool_call_id` and `decision` (default `reject`). Correlate the wait by tool-call ID. The handler sends no inline frame on missing or matched waits. A successful live resolution may emit a lifecycle notification. [Handler](../../src/gobby/servers/websocket/chat/_interaction_responses.py#L55) |

Inline validation emits `error` with `code` (default `ERROR`) and `message`;
a truthy `request_id` is echoed. The capture JSON holds the exact recorded field
sets and messages. `request_id` belongs to the request, `message_id` identifies the
assistant stream message, and `conversation_id` identifies the conversation.
An attached terminal session ID and a provider's SDK session ID have separate
roles. [Error encoder](../../src/gobby/servers/websocket/handlers/core.py#L36)
[Stream transport](../../src/gobby/servers/chat_stream_transport.py)

The live tool prompt is `tool_status` with `status: pending_approval`,
`tool_call_id`, `tool_name` and `arguments`. The plan prompt is
`plan_pending_approval` with `conversation_id`, `tool_call_id`,
`plan_content`, `allowed_prompts`, `source` and `options`. A plan dispatched
to an attached session can reply `plan_approval_dispatched` with
`target_session_id`, `decision`, `option_id` and `ok`.
[Tool event](../../src/gobby/servers/websocket/chat/_stream_events.py#L73)
[Plan prompt](../../src/gobby/servers/websocket/chat/_session_launch.py#L87)
[Attached plan response](../../src/gobby/servers/websocket/handlers/plan_approval.py#L435)

### Recorded WebSocket order

Each sequence starts at welcome. A row with only `connection_established` records
the absence of a reply for that input and fixture state. These orders come from
the [committed captures](../../tests/contracts/v3), with each streaming terminal
flag shown explicitly.

| Dispatch | Capture file | Ordered frames |
| --- | --- | --- |
| WS message ask_user_response | `chat_ws_ask_user_response.json` | `connection_established` |
| WS message attach_to_session | `chat_ws_attach_to_session.json` | `connection_established, attach_to_session_result` |
| WS message attach_to_session | `chat_ws_attach_to_session_missing.json` | `connection_established, error` |
| WS message chat_message | `chat_ws_chat_message_claude.json` | `connection_established, tts_status, mode_changed, session_info, chat_stream[done=false], chat_stream[done=true]` |
| WS message chat_message | `chat_ws_chat_message_codex.json` | `connection_established, tts_status, mode_changed, session_info, chat_stream[done=false], chat_stream[done=true]` |
| WS message chat_message | `chat_ws_chat_message_grok.json` | `connection_established, tts_status, mode_changed, session_info, chat_stream[done=false], chat_stream[done=true]` |
| WS message chat_message | `chat_ws_chat_message_invalid_provider.json` | `connection_established, error` |
| WS message clear_chat | `chat_ws_clear_chat.json` | `connection_established, chat_cleared` |
| WS message continue_in_chat | `chat_ws_continue_in_chat.json` | `connection_established, mode_changed, session_continued` |
| WS message continue_in_chat | `chat_ws_continue_in_chat_missing_source.json` | `connection_established, error` |
| WS message delete_chat | `chat_ws_delete_chat.json` | `connection_established, chat_deleted` |
| WS message delete_chat | `chat_ws_delete_chat_session.json` | `connection_established, chat_deleted` |
| WS message detach_from_session | `chat_ws_detach_from_session.json` | `connection_established, detach_from_session_result` |
| WS message detach_from_session | `chat_ws_detach_from_session_missing.json` | `connection_established, error` |
| WS message heartbeat | `chat_ws_heartbeat.json` | `connection_established` |
| WS message plan_approval_response | `chat_ws_plan_approval_response_bad_target.json` | `connection_established, error` |
| WS message plan_approval_response | `chat_ws_plan_approval_response_no_plan.json` | `connection_established` |
| WS message send_to_cli_session | `chat_ws_send_to_cli_session.json` | `connection_established, send_to_cli_session_result` |
| WS message send_to_cli_session | `chat_ws_send_to_cli_session_missing.json` | `connection_established, error` |
| WS message set_agent | `chat_ws_set_agent.json` | `connection_established, agent_changed` |
| WS message set_agent | `chat_ws_set_agent_missing_name.json` | `connection_established, error` |
| WS message set_mode | `chat_ws_set_mode.json` | `connection_established` |
| WS message set_mode | `chat_ws_set_mode_invalid.json` | `connection_established, error` |
| WS message set_project | `chat_ws_set_project.json` | `connection_established, project_switched` |
| WS message set_project | `chat_ws_set_project_missing.json` | `connection_established, error` |
| WS message set_provider | `chat_ws_set_provider.json` | `connection_established, provider_switched` |
| WS message set_provider | `chat_ws_set_provider_invalid.json` | `connection_established, error` |
| WS message set_worktree | `chat_ws_set_worktree.json` | `connection_established, worktree_switched` |
| WS message set_worktree | `chat_ws_set_worktree_missing_path.json` | `connection_established, error` |
| WS message stop_chat | `chat_ws_stop_chat.json` | `connection_established` |
| WS message tool_approval_response | `chat_ws_tool_approval_response.json` | `connection_established` |

For Claude, Codex and Grok the first `chat_stream` carries the text delta and
`content_blocks`. The terminal frame has empty `content`, the same correlation
fields, `sdk_session_id`, `session_ref` and `tool_calls_count`. Claude's
terminal also records `usage`. The successful provider scripts exercise a
short text turn. The event bridge also emits thinking, tool status, session and
mode updates when the provider supplies them. An exception during streaming
emits `chat_error` with `error` and `code`; cancellation emits an empty
`chat_stream` with `done: true` and `interrupted: true` if the client is reachable.
Stream finalization still preserves partial content and resets session activity
state on an abnormal exit. [Events](../../src/gobby/servers/websocket/chat/_stream_events.py#L103)
[Termination](../../src/gobby/servers/websocket/chat/_streaming.py#L250)

## Session HTTP routes

`POST /api/sessions/web-chat` accepts an object with optional nullable
`provider`, `project_id`, `cwd`, `model`, `reasoning_effort` and
`chat_mode` string fields. An absent, null or empty provider becomes
`claude`. The Python handler accepts `claude`, `grok`, `codex`, `droid`
and `agy`, resolves the project from the explicit project or working directory,
uses the local machine identity, and stores the sandbox policy hash. This
route accepts `reasoning_effort` in the model and does not pass it to the
registration call. It returns 200 with `{"status":"created","session":{...}}`
for a durable row with `session_type: web_chat`; provider launch happens on a
turn. Unavailable session storage gives 503, a missing machine registration
409, invalid provider or a value error 400, request model validation 422 and
an unexpected handler failure 500. [Request model](../../src/gobby/servers/models.py#L34)
[Handler](../../src/gobby/servers/routes/sessions/core.py#L244)

The ACP close and delete POSTs take the durable `session_id` in the path and
require no request body. Look up the session first. Unknown IDs return 404
and a terminal or other non-ACP session returns 400. Both operations check the
provider's availability and advertised capability, the recorded workspace
identity against the registered project/worktree roots, and the stored sandbox
policy. The service maps unavailable provider to 503 and unsupported operation
or workspace identity conflict to 409. It uses the persisted provider external
ID for the RPC. Close calls `session/close` and expires the row; delete calls
`session/delete` and removes the row, falling back to expiry on a referencing
foreign key. A successful call returns 200 with `{"session":{...}}` and
the corresponding session transition broadcasts once.
[Routes and error mapping](../../src/gobby/servers/routes/sessions/acp.py#L33)
[Lifecycle service](../../src/gobby/sessions/acp_lifecycle.py#L188)

The admission captures distinguish requests that reached the handler from 401
and 403 refusals. The recorded local operator, API key and ordinary cookie
reach each handler. The ACP admission fixtures target non-ACP sessions, so
reaching either handler returns 400. CORS preflights have separate OPTIONS
captures. Use the shared admission policy for caller scope and route checks.

| Route | Capture file | Status |
| --- | --- | --- |
| HTTP POST /api/sessions/web-chat | `sessions_http_web_chat.json` | `200` |
| HTTP POST /api/sessions/web-chat | `sessions_http_web_chat_invalid_provider.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_acp_close_not_acp.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_acp_close_unknown.json` | `404` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_acp_delete_not_acp.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_acp_delete_unknown.json` | `404` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_agent_token.json` | `401` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_api_key.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_api_key_selector.json` | `403` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_break_glass_selector.json` | `403` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_cookie.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_local_operator.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_machine_key_selector.json` | `403` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_managed_cookie.json` | `403` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_none.json` | `401` |
| HTTP POST /api/sessions/{session_id}/acp/close | `sessions_http_admission_post_sessions_session_id_acp_close_own_session_token.json` | `401` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_agent_token.json` | `401` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_api_key.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_api_key_selector.json` | `403` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_break_glass_selector.json` | `403` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_cookie.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_local_operator.json` | `400` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_machine_key_selector.json` | `403` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_managed_cookie.json` | `403` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_none.json` | `401` |
| HTTP POST /api/sessions/{session_id}/acp/delete | `sessions_http_admission_post_sessions_session_id_acp_delete_own_session_token.json` | `401` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_agent_token.json` | `401` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_api_key.json` | `200` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_api_key_selector.json` | `403` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_break_glass_selector.json` | `403` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_cookie.json` | `200` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_local_operator.json` | `200` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_machine_key_selector.json` | `403` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_managed_cookie.json` | `403` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_none.json` | `401` |
| HTTP POST /api/sessions/web-chat | `sessions_http_admission_post_sessions_web_chat_own_session_token.json` | `401` |

### Focused Python evidence

The fake-agent captures exercise idle callbacks and successful short streams.
These handler and test references cover live branches and successful ACP
operations via dedicated test runtimes. The handler defines wire behavior;
each focused test pins the indicated effect.

| Branch | Handler location | Focused Python test |
| --- | --- | --- |
| Python Live ask-user response | `src/gobby/servers/websocket/chat/_interaction_responses.py:29` | `tests/servers/test_chat_session.py::test_ask_user_question_blocks_until_answer` |
| Python Live tool approval response | `src/gobby/servers/websocket/chat/_interaction_responses.py:55` | `tests/servers/test_chat_session_permissions.py::test_wait_for_tool_approval_approve` |
| Python Live tool approval response | `src/gobby/servers/websocket/chat/_interaction_responses.py:55` | `tests/servers/test_chat_session_permissions.py::test_wait_for_tool_approval_reject` |
| Python Live plan approval response | `src/gobby/servers/websocket/handlers/plan_approval.py:455` | `tests/servers/test_plan_approval_response.py::test_handle_plan_approval_approve_pending_plan_unblocks_into_post_plan_mode` |
| Python Live plan approval response | `src/gobby/servers/websocket/handlers/plan_approval.py:455` | `tests/servers/test_plan_approval_response.py::test_handle_plan_approval_approve_managed_auto_continues_execution` |
| Python Provider stream error | `src/gobby/servers/websocket/chat/_streaming.py:275` | `tests/servers/websocket/chat/test_messaging.py::test_abnormal_stream_exit_persists_partial_message_and_idles_session` |
| Python Interrupted stream | `src/gobby/servers/websocket/chat/_streaming.py:257` | `tests/servers/websocket/chat/test_messaging.py::test_stream_cancellation_safely` |
| Python ACP close success | `src/gobby/servers/routes/sessions/acp.py:68` | `tests/servers/routes/test_sessions_acp_routes.py::test_close_returns_session_and_single_broadcast` |
| Python ACP close success | `src/gobby/sessions/acp_lifecycle.py:188` | `tests/sessions/test_acp_lifecycle_service.py::test_close_transitions_genuine_session_to_expired` |
| Python ACP delete success | `src/gobby/servers/routes/sessions/acp.py:81` | `tests/servers/routes/test_sessions_acp_routes.py::test_delete_returns_session_and_single_broadcast` |

## Timing, cancellation and limits

- The Python WebSocket server defaults to a 5 MiB incoming message, a 30 s
  ping interval and a 10 s pong timeout. Chat idle cleanup checks every 300 s
  and expires conversations after 1800 s without activity. The chat heartbeat
  updates conversation activity separately from transport keepalive.
  [Server settings](../../src/gobby/servers/websocket/models.py#L16)
  [Cleanup loop](../../src/gobby/servers/websocket/handlers/session_lifecycle.py#L213)
- The CLI attachment path validates the count and declared sizes before
  writing, limits decoded payloads as it writes, sanitizes path components
  and removes partial files on errors. The bounds are 10 attachments, 25 MiB
  each and 250 MiB total. Chat message attachment IDs use the configured
  per-file, per-message count and total limits of the attachment owner.
  [CLI attachments](../../src/gobby/servers/websocket/attachments.py#L22)
  [Bound attachments](../../src/gobby/servers/websocket/chat_attachments.py#L123)
- Keep provider deadlines with their owning adapter. ACP defaults to 30 s per
  ordinary request and 120 s for prompts, with provider prompt overrides and
  a 16 MiB stream read limit. ACP prompts use an out-of-band `session/cancel`
  for turn interruption. Droid and AGY stream-json readers use a progress
  deadline renewed by provider activity. Codex uses a 600 s turn budget and
  bounds its live turn-interrupt request to 1 s. Claude's SDK backend delegates
  the transport to the SDK. The plan decision wait has a 600 s default budget.
  [ACP](../../src/gobby/adapters/acp_client.py#L56)
  [Droid](../../src/gobby/servers/websocket/chat/backends/droid.py#L63)
  [AGY](../../src/gobby/servers/websocket/chat/backends/agy.py#L66)
  [Codex](../../src/gobby/servers/websocket/chat/backends/codex_turns.py#L36)
  [Claude](../../src/gobby/servers/websocket/chat/backends/claude.py)
  [Plan wait](../../src/gobby/servers/chat_session_permissions.py#L39)
- Replacing or stopping a turn tries a graceful provider interrupt for up
  to 0.5 s. If its task remains live, cancel and join it, wait 0.1 s for the
  SDK to settle, then drain stale response events before the next turn.
  A disconnected recipient may miss the final frame. Keep task ownership,
  message finalization and lifecycle consequences independent of frame delivery.
  [Cancel active chat](../../src/gobby/servers/websocket/chat/_session.py#L112)
  [Stream finalization](../../src/gobby/servers/websocket/chat/_streaming.py#L257)

## Native runtime ports

| Port | CHAT-2 responsibility and shared owner |
| --- | --- |
| Conversation store | Use CHAT-1 for history reads and writes and the existing durable conversation fence. The runtime owns turn state and writes user, assistant and tool data through that port. |
| Session registration and lookup | Use the sessions family for session identity, persistence, scope and terminal transitions. Supply the live web-chat and ACP resumability port and compaction delivery for session handoffs. Expose runtime readiness through the providers family's `WebChatHealth` seam. |
| Provider and ACP streaming | Own the live conversation registry, one cancellable turn per conversation and transport-neutral turn output. Use ACP-CLIENTS and the native provider adapters for launch, resume, RPC and cancellation. Share the supplied stream transport entry point with COMMS-2. |
| WebSocket delivery | Register the 17 dispatch entries with SEAM-WS. Bind welcome conversation IDs and pending-interaction rebroadcast to the connect seam. |
| Observation and continuation | Preserve admission and source ownership checks. Use AG-2 termination and AG-1 completion delivery. Use the bounded pane-input worker operation until TERM-HOST takes ownership. |
| Plan, tool and ask-user interactions | Create and resolve pending waits through AG-3's native turn reducer. Use the PROJ-1 metadata guard for project approval rules and the corresponding Codex and Droid permission decisions. HOOK-3 uses the same pending-interaction manager. The Python hold-open resolve path reads an unassigned attribute and can leave a waiter until timeout; CHAT-2 wires the actual reducer as ruled under D18. |
| Workspace and attachment cleanup | Use PROJ-2's lease-safe removal with the persisted locator on both layouts. Bind idle and expiry work through R4 and the pending-wait recovery pass through R3 according to the activation map. |
| Session wake | Bind AG-3's web-chat wake seam when the runtime goes native. Until the Python dispatcher retires, recheck persisted undelivered wake messages for live sessions every 5 s through R4. |
| Speech | Carry incoming `tts_enabled` intent and the `tts_status` and stream speech effects through the runtime's speech port. VOICE owns speech transport and provider execution. |

### Hook lifecycle

CHAT-2 owns the lifecycle port. Its interim D81 adapter runs the allow-listed
Python lifecycle operation through CP-WAVE3-CUT; CP-WAVE4-CUT rebinds it to
HOOK-3. For sessions without native hook authority, dispatch `SESSION_START`,
`BEFORE_AGENT`, `BEFORE_TOOL`, `AFTER_TOOL`, `PERMISSION_REQUEST`,
`PRE_COMPACT`, `STOP` and the plan-resolution `NOTIFICATION`. Dispatch
`SESSION_END`, `INTERRUPT` and ask-user/tool-approval `NOTIFICATION` for every
session, including AGY. Keep the prompt-delivery reservation with the runtime
and apply staged `BEFORE_AGENT` effects once delivery is reported. The
interim hop includes Python's pending-message piggyback and broadcasts.
[Python lifecycle](../../src/gobby/servers/websocket/chat/_lifecycle.py#L119)
[Launch](../../src/gobby/servers/websocket/chat/_session_launch.py#L106)
[Plan notification](../../src/gobby/servers/websocket/handlers/plan_approval.py#L83)

Ruling 44 governs missing decision verdicts. A managed pre-tool or permission
decision goes directly to the daemon on the existing deadline hierarchy. A
missing verdict denies on a spawned seat and produces a visible warning while
allowing the action on an unspawned seat. Explicit denials bind every seat.
Observer events never block. The short fake-provider streams record no
missing-verdict branch, so the ruling supplies this behavior.
[Port rulings](../port/rulings.md)
