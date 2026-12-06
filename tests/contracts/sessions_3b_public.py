"""Capture public responses from the staged Python worker and faulted route fixtures."""

from __future__ import annotations

import gzip
import hashlib
import json
from collections.abc import Mapping
from pathlib import Path
from typing import Any, cast

import httpx

from tests.contracts import pilot_replay, recorder_v3
from tests.contracts.sessions_3b_summary import (
    frozen_since_cases,
    messages_machine_fixture,
    observe_summary_notifications,
    record_summary_success,
    summary_fault_cases,
)
from tests.contracts.sessions_transcripts_support import normalize_paths

_HTTP = "sessions_http"
_MCP = "sessions_mcp"
_LOCAL = "21000000-0000-4000-8000-000000000002"
_REMOTE = "21000000-0000-4000-8000-0000000000a7"
_UNKNOWN = "58100000-0000-4000-9000-000000000001"
_NOT_FOUND = {"status": 404, "body": {"detail": "Session not found"}}


def _transcript(messages: list[str], *, timestamp: str = "2026-01-01T00:00:00Z") -> str:
    return "".join(
        json.dumps(
            {
                "type": "user",
                "uuid": f"synthetic-{index}",
                "timestamp": timestamp,
                "message": {"role": "user", "content": message},
            }
        )
        + "\n"
        for index, message in enumerate(messages, start=1)
    )


def _template(name: str) -> dict[str, Any]:
    return recorder_v3.read_template(recorder_v3.TEMPLATE_DIR / f"{name}.json")


def _response(response: httpx.Response) -> dict[str, Any]:
    return {"status": response.status_code, "body": response.json()}


def _entry(
    request: Mapping[str, Any],
    response: Mapping[str, Any],
    *,
    harness: str = "worker_door",
    **evidence: Any,
) -> dict[str, Any]:
    return {
        "harness": harness,
        "provenance": "synthetic",
        "request": dict(request),
        "response": response,
        **evidence,
    }


def _group(groups: pilot_replay.ReplayGroups, case: Mapping[str, Any]) -> pilot_replay.GroupDaemon:
    return cast("pilot_replay.GroupDaemon", groups.daemon_for(case))


def _observe(
    groups: pilot_replay.ReplayGroups, case: Mapping[str, Any]
) -> tuple[dict[str, Any], pilot_replay.GroupDaemon]:
    daemon = _group(groups, case)
    collected = pilot_replay.collect_redact_normalize(
        case, daemon=daemon, after_pass_observation=None
    )
    observed = collected.response
    if case["kind"] == "mcp":
        invocation = case["invocation"]
        request = dict(invocation)
        response = {"status": invocation.get("expected_status", 200), "body": observed}
    else:
        request = {"credential": case["credential"], **case["request"]}
        response = {"status": observed["status"], "body": observed["body"]}
    evidence: dict[str, Any] = {}
    if case.get("db_delta") or case.get("side_effects"):
        evidence["effects"] = [
            *({"database": delta} for delta in collected.db_delta or [] if delta),
            *({"observed": effect} for effect in collected.side_effects or [] if effect),
        ]
    return _entry(request, response, **evidence), daemon


def _request(
    daemon: pilot_replay.GroupDaemon,
    method: str,
    path: str,
    *,
    query: Mapping[str, Any] | None = None,
    body: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    with httpx.Client(base_url=daemon.daemon.http_url, trust_env=False, timeout=30) as client:
        response = client.request(
            method,
            path,
            params=query,
            headers=daemon.daemon.operator_headers(),
            json=body,
        )
    observed = _response(response)
    observed = normalize_paths(observed, {str(daemon.run_home.parent): "<run>"})
    if isinstance(observed["body"], dict) and "response_time_ms" in observed["body"]:
        observed["body"]["response_time_ms"] = "<elapsed>"
    return _entry({"method": method, "path": path, "query": query or {}, "body": body}, observed)


def _remote_candidate(record: dict[str, Any], *, owner: str = _REMOTE, local: str = _LOCAL) -> None:
    session_id = record["request"]["path"].split("/")[3]
    record["candidate_response"] = {
        "status": 403,
        "body": {
            "detail": f"Session {session_id} belongs to remote machine {owner}; local machine is {local}"
        },
    }


def _replace_transcript(daemon: pilot_replay.GroupDaemon, session_id: str, text: str) -> Path:
    path = daemon.run_home / f"{session_id}.jsonl"
    path.write_text(text, encoding="utf-8")
    with daemon.run.connect() as conn:
        conn.execute(
            "UPDATE sessions SET transcript_path = %s WHERE id = %s", (str(path), session_id)
        )
    return path


def _messages_storage(worker: pilot_replay.GroupDaemon, route: str) -> dict[str, Any]:
    session_id = route.split("/")[3]
    open_call = {
        "type": "assistant",
        "uuid": "synthetic-open",
        "timestamp": "2026-01-01T00:00:00Z",
        "message": {
            "id": "synthetic-message",
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "synthetic-tool", "name": "Bash", "input": {}}],
        },
    }
    close_call = {
        "type": "user",
        "uuid": "synthetic-close",
        "timestamp": "2026-01-01T00:00:01Z",
        "message": {
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "synthetic-tool", "content": "finished"}
            ],
        },
    }
    # Keep the returned page small while forcing its unresolved tool past the work span.
    middle = _transcript(["Synthetic intervening message."] * 205 + ["x" * 131_072] * 80)
    text = f"{json.dumps(open_call)}\n{middle}{json.dumps(close_call)}\n"
    large_path = _replace_transcript(worker, session_id, text)
    large = _request(worker, "GET", route, query={"limit": 10000})
    if large["response"]["body"].get("degraded_reason") != "max_span_exceeded":
        raise RuntimeError("large synthetic page did not exceed its work span")
    large["fixture"] = {"padding_groups": 80, "padding_bytes_per_group": 131_072}
    large_path.unlink()
    with worker.run.connect() as conn:
        conn.execute(
            "UPDATE sessions SET external_id = 'synthetic-archived', transcript_path = NULL WHERE id = %s",
            (session_id,),
        )
    archive = worker.run_home / "session_transcripts" / "synthetic-archived.jsonl.gz"
    archive.parent.mkdir(parents=True, exist_ok=True)
    with gzip.open(archive, "wt", encoding="utf-8") as stream:
        stream.write(_transcript(["Synthetic archived question.", "Synthetic archived follow-up."]))
    fallback = _request(worker, "GET", route)
    fallback["fixture"] = {"archive": "synthetic-archived.jsonl.gz"}
    return {"messages.large_page_degraded": large, "messages.archive_fallback": fallback}


def _messages(groups: pilot_replay.ReplayGroups) -> dict[str, Any]:
    head, worker = _observe(groups, _template("sessions_http_messages_local"))
    path = head["request"]["path"]
    output = {"messages.head": head}
    for identifier, query in (
        ("tail", {"order": "tail", "limit": 1}),
        ("offset", {"offset": 1, "limit": 1}),
        ("limit_low", {"limit": 0}),
        ("limit_high", {"limit": 10000}),
    ):
        output[f"messages.{identifier}"] = _request(worker, "GET", path, query=query)
    output["messages.unknown_session"] = _request(
        worker, "GET", f"/api/sessions/{_UNKNOWN}/messages"
    )
    remote, remote_worker = _observe(groups, _template("sessions_http_messages_remote_owner"))
    _remote_candidate(remote)
    output["messages.remote_owner"] = remote
    remote_path = remote["request"]["path"]
    unavailable = messages_machine_fixture(remote_worker, remote_path, owner=_REMOTE, local=None)
    _remote_candidate(unavailable, local="unavailable")
    output["messages.unavailable_local_machine"] = unavailable
    unassigned = messages_machine_fixture(remote_worker, remote_path, owner=None, local=_LOCAL)
    _remote_candidate(unassigned, owner="unassigned")
    output["messages.unassigned_owner"] = unassigned
    same_project, _ = _observe(
        groups,
        _template("sessions_http_admission_get_sessions_session_id_messages_managed_cookie"),
    )
    output["messages.confined_same_project"] = same_project
    foreign = _template(
        "sessions_http_admission_get_sessions_session_id_transcript_status_managed_cookie"
    )
    foreign["request"]["path"] = path
    foreign["mask"] = ["/response/body/response_time_ms"]
    record, _ = _observe(groups, foreign)
    record["candidate_response"] = _NOT_FOUND
    output["messages.confined_foreign_project"] = record
    output.update(_messages_storage(worker, path))
    return output


def _token_events(groups: pilot_replay.ReplayGroups) -> dict[str, Any]:
    base = _template("sessions_http_token_events")
    empty, worker = _observe(groups, base)
    path = empty["request"]["path"]
    session_id = path.split("/")[3]
    with worker.run.connect() as conn:
        conn.execute(
            """
            INSERT INTO token_events (
                id, session_id, project_id, message_id, source, origin, model,
                input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                event_at, created_at, api_calls
            ) OVERRIDING SYSTEM VALUE
            SELECT v.event_id, s.id, s.project_id, v.message_id, 'claude', 'transcript',
                'synthetic-model', 11, 3, 0, 0, v.at::timestamptz, v.at::timestamptz, v.calls
            FROM sessions s
            CROSS JOIN (VALUES
                (24, 'legacy-message', '2026-01-01T00:00:00Z', NULL::integer),
                (25, 'second', '2026-01-01T00:00:01Z', NULL::integer),
                (26, 'third', '2026-01-01T00:00:01Z', 2)
            ) AS v(event_id, message_id, at, calls)
            WHERE s.id = %s
            """,
            (session_id,),
        )
    output = {}
    for identifier, query in (
        ("default", {}),
        ("limit_low", {"limit": 0}),
        ("limit_high", {"limit": 2001}),
        ("tied_order", {"limit": 2}),
        ("api_calls", {"limit": 3}),
        ("legacy_columns", {"since": "2026-01-01T00:00:00Z"}),
        ("since_empty", {"since": ""}),
        ("since_valid", {"since": "2026-01-01T00:00:01Z"}),
    ):
        output[f"token_events.{identifier}"] = _request(worker, "GET", path, query=query)
    output.update(frozen_since_cases(worker, path))
    unknown, _ = _observe(groups, _template("sessions_http_token_events_unknown"))
    output["token_events.unknown_session"] = unknown
    foreign = _template(
        "sessions_http_admission_get_sessions_session_id_token_events_managed_cookie"
    )
    foreign["request"]["path"] = path
    record, _ = _observe(groups, foreign)
    record["candidate_response"] = _NOT_FOUND
    output["token_events.confined_foreign_project"] = record
    return output


def _tool(daemon: pilot_replay.GroupDaemon, tool: str, args: Mapping[str, Any]) -> dict[str, Any]:
    return _request(daemon, "POST", f"/api/mcp/gobby-sessions/tools/{tool}", body=args)


def _schema_hash(record: Mapping[str, Any]) -> str:
    tool = record["response"]["body"]["result"]["structuredContent"]["tool"]
    schema = {key: tool[key] for key in ("name", "description", "inputSchema")}
    data = json.dumps(schema, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(data.encode("utf-8")).hexdigest()


def _mcp_tools(groups: pilot_replay.ReplayGroups) -> dict[str, Any]:
    get_schema, _ = _observe(groups, _template("sessions_mcp_schema_get_session_messages"))
    search_schema, _ = _observe(
        groups, _template("sessions_mcp_schema_search_session_messages_case")
    )
    get_hash, search_hash = _schema_hash(get_schema), _schema_hash(search_schema)
    get = _template("sessions_mcp_messages")
    _, worker = _observe(groups, get)
    args = get["invocation"]["arguments"]
    tool = get["invocation"]["tool"]
    full = _tool(worker, tool, {**args, "full_content": True})
    without = _tool(worker, tool, {**args, "full_content": False})
    without["reference_full_content_response"] = full["response"]
    search = _template("sessions_mcp_search_messages")
    _, search_worker = _observe(groups, search)
    search_args = search["invocation"]["arguments"]
    search_tool = search["invocation"]["tool"]
    refusal_case = _template("sessions_mcp_messages_remote_owner")
    refusal, remote_worker = _observe(groups, refusal_case)
    remote_args = refusal_case["invocation"]["arguments"]
    malformed, _ = _observe(groups, _template("sessions_mcp_search_messages_bad_cursor"))
    search_fixture = ["Synthetic tied first", "Synthetic tied second", "Synthetic tied third"]
    _replace_transcript(search_worker, search_args["session_id"], _transcript(search_fixture))
    search_args = {**search_args, "query": "tied"}
    tied = _tool(search_worker, search_tool, search_args)
    tied["fixture"] = search_fixture
    first = _tool(search_worker, search_tool, {**search_args, "limit": 1})
    cursor = first["response"]["body"]["result"]["next_cursor"]
    continued = _tool(search_worker, search_tool, {**search_args, "cursor": cursor})
    continued["first_page"] = first
    foreign = _tool(worker, search_tool, {**args, "query": "tied", "cursor": cursor})
    output = {
        "mcp_get_messages.schema": get_schema,
        "mcp_get_messages.full_content_noop": without,
        "mcp_get_messages.limit_low": _tool(worker, tool, {**args, "limit": 0}),
        "mcp_get_messages.limit_high": _tool(worker, tool, {**args, "limit": 10000}),
        "mcp_get_messages.machine_refusal": refusal,
        "mcp_search_messages.schema": search_schema,
        "mcp_search_messages.limit_low": _tool(
            search_worker, search_tool, {**search_args, "limit": 0}
        ),
        "mcp_search_messages.limit_high": _tool(
            search_worker, search_tool, {**search_args, "limit": 10000}
        ),
        "mcp_search_messages.tied_groups": tied,
        "mcp_search_messages.continuation": continued,
        "mcp_search_messages.foreign_cursor": foreign,
        "mcp_search_messages.malformed_cursor": malformed,
        "mcp_search_messages.machine_refusal": _tool(
            remote_worker, search_tool, {**remote_args, "query": "synthetic"}
        ),
    }
    for namespace, name, template in (
        ("get", tool, "sessions_http_admission_get_sessions_session_id_managed_cookie"),
        ("search", search_tool, "sessions_http_admission_get_sessions_usage_managed_cookie"),
    ):
        case = _template(template)
        case["request"] = {
            "method": "POST",
            "path": f"/api/mcp/gobby-sessions/tools/{name}",
            "query": {},
            "headers": {},
            "body": {**args, **({"query": "synthetic"} if namespace == "search" else {})},
        }
        denied, _ = _observe(groups, case)
        output[f"mcp_{namespace}_messages.confined_tool_door"] = denied
    for key, record in output.items():
        record["schema_hash"] = get_hash if key.startswith("mcp_get_messages.") else search_hash
    return output


def _summary_cases(groups: pilot_replay.ReplayGroups) -> dict[str, Any]:
    update = _template("sessions_http_update_summary")
    success, worker = _observe(groups, update)
    update_path = update["request"]["path"]
    effects = success.get("effects", [])
    success["effects"] = effects
    unknown, _ = _observe(groups, _template("sessions_http_update_summary_unknown"))
    unknown.setdefault("effects", [])
    generate_unknown, _ = _observe(groups, _template("sessions_http_generate_summary_unknown"))
    generate_unknown.setdefault("effects", [])
    remote = _template("sessions_http_messages_remote_owner")["request"]["path"]
    output = {
        "update_summary.success": success,
        "update_summary.unknown_session": unknown,
        "update_summary.missing_fields": _request(worker, "POST", update_path, body={}),
        "generate_summary.unknown_session": generate_unknown,
        "generate_summary.remote_owner": _request(
            worker, "POST", remote.replace("/messages", "/generate-summary")
        ),
    }
    for identifier, template in (
        ("update_summary", "sessions_http_admission_post_sessions_update_summary_managed_cookie"),
        (
            "generate_summary",
            "sessions_http_admission_post_sessions_session_id_generate_summary_managed_cookie",
        ),
    ):
        case = _template(template)
        request = case["request"]
        session_id = (
            request["body"]["session_id"]
            if identifier == "update_summary"
            else request["path"].split("/")[3]
        )

        def send(request_case: Mapping[str, Any] = case) -> dict[str, Any]:
            return _observe(groups, request_case)[0]

        record, notifications = observe_summary_notifications(
            _group(groups, case), session_id, send
        )
        assert not notifications
        record.setdefault("effects", []).append({"notifications": notifications})
        output[f"{identifier}.confined_post"] = record
    output.update(record_summary_success(worker, update))
    return output


def record_public(groups: pilot_replay.ReplayGroups) -> dict[str, Any]:
    output = {
        **_messages(groups),
        **_token_events(groups),
        **_mcp_tools(groups),
        **_summary_cases(groups),
        **summary_fault_cases(),
    }
    for identifier, case in output.items():
        if identifier.startswith(("update_summary.", "generate_summary.")):
            case.setdefault("effects", [])
    return output
