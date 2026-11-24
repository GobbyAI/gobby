"""The harness inputs a hook envelope case needs: the checkout placeholder, the envelope id
header and the principal seed's session source.

A hook envelope names the case's seeded checkout as its ``cwd``, carries its envelope id in
``X-Gobby-Envelope-Id``, and comes from the session source of the CLI it imitates. Tests that
need a database use a per-run database on the isolated test hub.
"""

from __future__ import annotations

import secrets
import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import httpx
import pytest

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts import pilot_policy, recorder_v3, recorder_v3_case, recorder_v3_seeds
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


def _session_source(database: PostgresHubDatabase, session_id: str) -> str | None:
    with database.transaction() as connection:
        row = connection.execute(
            "SELECT source FROM sessions WHERE id = %s", (session_id,)
        ).fetchone()
    return None if row is None else str(row["source"])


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
