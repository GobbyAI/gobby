"""The harness inputs a hook envelope case needs: the checkout placeholder, the envelope id
header and the principal seed's session source.

A hook envelope names the case's seeded checkout as its ``cwd``, carries its envelope id in
``X-Gobby-Envelope-Id``, and comes from the session source of the CLI it imitates. Tests that
need a database use a per-run database on the isolated test hub.
"""

from __future__ import annotations

import secrets
import subprocess
import time
import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import httpx
import pytest

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.workflows.state_manager import SessionVariableManager
from tests.contracts import (
    pilot_policy,
    recorder_v3,
    recorder_v3_case,
    recorder_v3_isolation,
    recorder_v3_seeds,
    recorder_v3_startup,
)
from tests.contracts.pilot_policy import SendRefusedError
from tests.contracts.recorder_daemon_v3 import _apply_schema
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import SeededCase, SeedError

ORIGIN = "http://127.0.0.1:47301"
HOOKS_ROUTE = "/api/hooks/execute"
ENVELOPE_HEADER = "X-Gobby-Envelope-Id"
CHECKOUT = "@checkout@"


@contextmanager
def _migrated(tmp_path: Path) -> Iterator[tuple[PostgresHubDatabase, str]]:
    """A per-run database with the checkout's schema applied; yields it and its run token."""
    home = tmp_path / "schema-home"
    home.mkdir(parents=True, exist_ok=True)
    with recorder_v3.open_run_database() as run:
        _apply_schema(run.url, home)
        database = PostgresHubDatabase(run.url)
        try:
            yield database, run.name.rsplit("_", 1)[1][:8]
        finally:
            database.close()


def _envelope(name: str) -> dict[str, Any]:
    return {
        "schema_version": 1,
        "hook_type": "PreToolUse",
        "source": "claude",
        "input_data": {"session_id": f"{name}/seat", "cwd": CHECKOUT},
    }


def test_checkout_placeholder_resolves_to_the_seeded_checkout(tmp_path: Path) -> None:
    checkout = tmp_path / "projects" / "synthetic_hook_checkout"
    seeded = SeededCase(project_id=str(uuid.uuid4()), checkout=checkout)
    resolved = recorder_v3_seeds.resolve_placeholders(
        {"body": _envelope("synthetic_hook_checkout"), "list": [CHECKOUT]},
        seeded=seeded,
        case_name="synthetic_hook_checkout",
    )
    assert resolved["body"]["input_data"]["cwd"] == str(checkout), (
        "the checkout placeholder does not resolve to the seeded case checkout"
    )
    assert resolved["list"] == [str(checkout)], "a listed checkout placeholder is not resolved"


def test_checkout_placeholder_without_a_project_seed_raises(tmp_path: Path) -> None:
    case = {
        "name": "synthetic_hook_no_project",
        "kind": "http",
        "credential": "operator",
        "request": {"method": "POST", "path": HOOKS_ROUTE, "body": _envelope("synthetic")},
    }
    assert recorder_v3_case.is_pilot(case), "a case naming the checkout is not a pilot case"
    daemon = SimpleNamespace(home=tmp_path / "home")
    with httpx.Client(trust_env=False) as client, pytest.raises(SeedError, match="checkout"):
        recorder_v3_case.prepare_case(
            None, daemon, case, client=client, registry=SecretRegistry(), operator={}
        )


def test_hook_envelope_id_header_passes_the_send_check(tmp_path: Path) -> None:
    run_root = tmp_path / "run"
    (run_root / ".gobby-home").mkdir(parents=True)
    name = "synthetic_hook_envelope"
    credential = {
        "Authorization": "Bearer gobby-agent-v1." + secrets.token_urlsafe(48),
        "X-Gobby-Agent-Run-Id": str(uuid.uuid4()),
        "X-Gobby-Session-Id": str(uuid.uuid4()),
    }
    template: dict[str, Any] = {"method": "POST", "path": HOOKS_ROUTE, "query": {}, "headers": {}}
    bare: dict[str, Any] = {
        "name": name,
        "kind": "http",
        "credential": "agent_run:seat",
        "request": template,
    }
    body = _envelope(name)
    request = httpx.Request("POST", f"{ORIGIN}{HOOKS_ROUTE}", headers=credential, json=body)
    pilot_policy.check_send(request, case=bare, run_root=run_root, origin=ORIGIN)
    case = {**bare, "request": {**template, "headers": {ENVELOPE_HEADER: name}}}
    sent = httpx.Request(
        "POST",
        f"{ORIGIN}{HOOKS_ROUTE}",
        headers={**credential, ENVELOPE_HEADER: name},
        json=body,
    )
    refusal: str | None = None
    try:
        pilot_policy.check_send(sent, case=case, run_root=run_root, origin=ORIGIN)
    except SendRefusedError as error:
        refusal = str(error)
    assert refusal is None, f"a hooks case setting {ENVELOPE_HEADER} is refused: {refusal}"


def test_run_command_effect_is_checked_by_its_command_argv() -> None:
    def definitions(command: list[str]) -> dict[str, Any]:
        effect = {"type": "run_command", "command": command}
        body = {"event": "after_tool", "effects": [effect]}
        return {"rules": [{"name": "synthetic-hook-run", "definition": body}]}

    policy = {"daemon_side": [{"kind": "run_command", "argv": ["printf", "{}"]}]}
    listed = recorder_v3_startup.check_daemon_side_calls(
        definitions(["printf", "{}"]), policy=policy
    )
    assert listed == [], f"a listed run_command argv is refused: {listed}"
    unlisted = recorder_v3_startup.check_daemon_side_calls(
        definitions(["printf", "other"]), policy=policy
    )
    assert unlisted, "an unlisted run_command argv passes the daemon-side check"


def _session_source(database: PostgresHubDatabase, session_id: str) -> str | None:
    with database.transaction() as connection:
        row = connection.execute(
            "SELECT source FROM sessions WHERE id = %s", (session_id,)
        ).fetchone()
    return None if row is None else str(row["source"])


def _run_child_session(database: PostgresHubDatabase, run_id: str) -> str | None:
    with database.transaction() as connection:
        row = connection.execute(
            "SELECT child_session_id FROM agent_runs WHERE id = %s", (run_id,)
        ).fetchone()
    return None if row is None else str(row["child_session_id"])


def test_fixed_session_principal_registers_under_its_fixed_id(tmp_path: Path) -> None:
    name = "synthetic_hook_fixed"
    case = {
        "name": name,
        "seed": [
            {"project": {}},
            {"principal": {"label": "plain", "kind": "agent_run", "agent": "synthetic"}},
            {
                "principal": {
                    "label": "seat",
                    "kind": "agent_run",
                    "agent": "synthetic",
                    "fixed_session": True,
                    "variables": {"synthetic_vector": "fixed"},
                }
            },
        ],
    }
    expected = recorder_v3_seeds.fixed_session_id(name, "seat")
    with _migrated(tmp_path) as (database, token):
        seeded = recorder_v3_seeds.apply_case_seeds(
            case, database=database, run_root=tmp_path / "run", run_token=token
        )
        seat = seeded.principals["seat"]
        plain = seeded.principals["plain"]
        assert seat.run_id is not None and plain.run_id is not None
        seat_child = _run_child_session(database, seat.run_id)
        plain_child = _run_child_session(database, plain.run_id)
        variables = SessionVariableManager(database).get_variables(seat.session_id)
    assert seat.session_id == expected, f"the fixed seat registers as {seat.session_id}"
    assert seat_child == expected, f"the seat's run names child session {seat_child}"
    assert variables.get("synthetic_vector") == "fixed", "the seat's variables are not seeded"
    assert plain.session_id != recorder_v3_seeds.fixed_session_id(name, "plain"), (
        "a principal without fixed_session is registered under the fixed id"
    )
    assert plain_child == plain.session_id, "the plain principal's run names another session"


def test_startup_notice_wait_returns_once_the_notice_is_logged(tmp_path: Path) -> None:
    log_file = tmp_path / "daemon.log"
    log_file.write_text("INFO - sessions.daemon_notices - Daemon notice sent: recipients=0\n")
    skipped = tmp_path / "skipped.log"
    skipped.write_text("DEBUG - Skipping daemon notice; session storage unavailable\n")
    refused = tmp_path / "refused.log"
    refused.write_text(
        'WARNING - lifecycle - Daemon notice refused | notice=Back | error_code=Some("x")\n'
    )
    deadline = tmp_path / "deadline.log"
    deadline.write_text("WARNING - lifecycle - Daemon notice reached its deadline\n")
    for logged in (log_file, skipped, refused, deadline):
        started = time.monotonic()
        recorder_v3_isolation.await_startup_notice(logged, timeout=5.0)
        waited = time.monotonic() - started
        assert waited < 1.0, f"the wait on {logged.name} ran {waited:.2f}s past a logged notice"


def test_startup_notice_wait_raises_without_the_notice(tmp_path: Path) -> None:
    log_file = tmp_path / "daemon.log"
    log_file.write_text("INFO - runner - Daemon health ok\n")
    with pytest.raises(RuntimeError, match="no startup notice") as timed_out:
        recorder_v3_isolation.await_startup_notice(log_file, timeout=0.3)
    exited = subprocess.Popen(["true"])
    exited.wait()
    with pytest.raises(RuntimeError, match="exited before") as ended:
        recorder_v3_isolation.await_startup_notice(log_file, process=exited, timeout=5.0)
    for error in (timed_out.value, ended.value):
        assert str(log_file) in str(error), "the error does not name the daemon log"
        assert "Daemon health ok" not in str(error), "the error carries raw daemon log text"


def test_principal_seed_source_key_sets_the_session_source(tmp_path: Path) -> None:
    case = {
        "name": "synthetic_hook_source",
        "seed": [
            {"project": {}},
            {"principal": {"label": "plain", "kind": "agent_run", "agent": "synthetic"}},
            {
                "principal": {
                    "label": "agy",
                    "kind": "agent_run",
                    "agent": "synthetic",
                    "source": "agy",
                }
            },
        ],
    }
    with _migrated(tmp_path) as (database, token):
        seeded = recorder_v3_seeds.apply_case_seeds(
            case, database=database, run_root=tmp_path / "run", run_token=token
        )
        plain = _session_source(database, seeded.principals["plain"].session_id)
        agy = _session_source(database, seeded.principals["agy"].session_id)
    assert plain == "claude", f"a principal seed without a source registers {plain!r}"
    assert agy == "agy", f"a principal seed with source agy registers its session as {agy!r}"
