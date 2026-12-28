"""Seed and read the rows the service lifecycle wake cases use, in a full-daemon harness home.

``service_wake_seed.py <command> <home> [args...]`` reads the run database's URL from
``<home>/service-database-url``, which the harness seed writes, and prints one JSON object:

- ``session <home> <external_id> [<agent_depth>]``: registers an idle terminal session of the
  E2E project for this machine, at that agent depth (default 0), and prints ``{"session_id"}``;
- ``pane-session <home> <external_id>``: registers that idle terminal session at depth 0 and
  writes the park bootstrap's fakes file, so every worker start opens a real pane for it on the
  started terminal host, running a program the worker's PATH resolves as the Claude CLI; prints
  ``{"session_id"}``;
- ``live-wake <home> <session_id>``: prints ``{"live_wake_sent_at"}``, the session's recorded
  live-wake time or null;
- ``message <home> <session_id>``: writes one undelivered message to that session from itself
  and prints ``{"message_id"}``;
- ``message-state <home> <message_id>``: prints ``{"delivered_at"}``, an ISO time or null;
- ``latest-message <home> <session_id>``: prints ``{"message_id", "delivered_at"}`` of the
  newest message to that session;
- ``channel <home> <channel_type> <name>``: writes an enabled channel of that type, stores the
  communications subsystem's ``enabled`` override and prints ``{"channel"}``;
- ``inbound-state <home> <name>``: prints ``{"stored"}``, the inbound rows the channel holds;
- ``config <home> <key>=<json> [...]``: stores those configuration overrides in the run
  database and prints ``{"revision"}``;
- ``credentials <home>``: seeds the hook authentication cases' credentials as the backend
  authentication tests build them, against the daemon's own signing key and its break-glass
  file, which it writes when missing: a registered session for the hook bodies, a live agent
  run of it, an agent bearer bound to both and one bound to a run that does not exist, and a
  database session cookie for the machine's owner; prints ``{"user_id", "machine_id", "run_id",
  "inactive_run_id", "external_id", "session_id", "project_id", "bearer", "inactive_bearer",
  "session_cookie", "break_glass"}``;
- ``unresolved-run <home>``: seeds a running agent run and a pre-bind hook that names it and that
  another owner is still processing, so every barrier drain times out and leaves the run
  unresolved; prints ``{"run_id", "envelope_id"}``;
- ``run-state <home> <run_id>``: prints ``{"status"}``, the agent run's status or null;
- ``cron-job <home> <name>``: writes an enabled hourly handler job of the E2E project whose
  next run is a day away, so no tick runs it, and prints ``{"job_id"}``;
- ``cron-runs <home>``: prints ``{"runs"}``, the number of cron run rows.

It refuses unless the test guard is set and ``GOBBY_E2E_ISOLATED_HOME`` names the same home.
"""

from __future__ import annotations

import json
import os
import sys
from collections.abc import Callable
from pathlib import Path
from typing import Any

PROJECT_ID = "00000000-0000-0000-0000-000000000e2e"
CONTENT = "service lifecycle probe"
DATABASE_URL_FILE = "service-database-url"
# The park bootstrap's fakes file, which every worker start reads, and its pane program: it reads
# no input and stays running until the host stops it.
FAKES_FILE = "recovery-fakes.json"
PANE_COMMAND = ["/bin/sleep", "86400"]
PANE_CLI = "claude"
LIVE_WAKE_VARIABLE = "live_wake_sent_at"


def _database(home: Path) -> Any:
    from gobby.storage.hub.postgres import PostgresHubDatabase

    url = (home / DATABASE_URL_FILE).read_text(encoding="utf-8").strip()
    if os.environ.get("GOBBY_E2E_ISOLATED_HOME") != str(home):
        raise RuntimeError("GOBBY_E2E_ISOLATED_HOME must name the harness home")
    return PostgresHubDatabase(url)


def _machine_id(home: Path) -> str:
    return (home / "machine_id").read_text(encoding="utf-8").strip()


def session(
    home: Path, external_id: str, agent_depth: str = "0", provider: str = "claude"
) -> dict[str, Any]:
    from gobby.storage.sessions import SessionManager

    db = _database(home)
    registered = SessionManager(db).register(
        external_id=external_id,
        machine_id=_machine_id(home),
        source=provider,
        project_id=PROJECT_ID,
        session_type="terminal",
        agent_depth=int(agent_depth),
    )
    db.execute("UPDATE sessions SET status = 'idle' WHERE id = %s", (registered.id,))
    return {"session_id": registered.id}


def pane_session(home: Path, external_id: str) -> dict[str, Any]:
    registered = session(home, external_id)
    pane = {"session_id": registered["session_id"], "project_id": PROJECT_ID}
    pane["command"] = PANE_COMMAND
    fakes = {"panes": [pane], "agent_cli": PANE_CLI}
    (home / FAKES_FILE).write_text(json.dumps(fakes), encoding="utf-8")
    return registered


def live_wake(home: Path, session_id: str) -> dict[str, Any]:
    row = _database(home).fetchone(
        "SELECT variables ->> %s AS sent_at FROM session_variables WHERE session_id = %s",
        (LIVE_WAKE_VARIABLE, session_id),
    )
    return {"live_wake_sent_at": None if row is None else row["sent_at"]}


def clear_live_wake(home: Path, session_id: str) -> dict[str, Any]:
    _database(home).execute(
        "UPDATE session_variables SET variables = variables - %s::text WHERE session_id = %s",
        (LIVE_WAKE_VARIABLE, session_id),
    )
    return live_wake(home, session_id)


def message(home: Path, session_id: str) -> dict[str, Any]:
    from gobby.storage.inter_session_messages import InterSessionMessageManager

    created = InterSessionMessageManager(_database(home)).create_message(
        from_session=session_id, to_session=session_id, content=CONTENT
    )
    return {"message_id": created.id}


def message_state(home: Path, message_id: str) -> dict[str, Any]:
    row = _database(home).fetchone(
        "SELECT delivered_at FROM inter_session_messages WHERE id = %s", (message_id,)
    )
    delivered = None if row is None or row["delivered_at"] is None else row["delivered_at"]
    return {"delivered_at": None if delivered is None else delivered.isoformat()}


def _decode_jsonb(value: Any) -> Any:
    """Decode the serialized containers returned by the hub database."""
    return json.loads(value) if isinstance(value, str) else value


def grok_briefing(home: Path, session_id: str) -> dict[str, Any]:
    row = _database(home).fetchone(
        "SELECT variables::jsonb -> 'grok_pending_briefing' AS briefing "
        "FROM session_variables WHERE session_id = %s",
        (session_id,),
    )
    briefing = _decode_jsonb(row["briefing"]) if row else None
    return {"ids": [item["id"] for item in briefing or []]}


def old_receipt(
    home: Path, session_id: str, envelope_id: str, message_id: str = ""
) -> dict[str, Any]:
    import json
    import uuid

    payload: dict[str, Any] = {"session_id": session_id}
    if message_id:
        payload.update(pending_message_ids=[message_id], pending_message_session_id=session_id)
    receipt_id = str(uuid.uuid4())
    _database(home).execute(
        "INSERT INTO hook_receipt_effects (receipt_id, session_id, original_envelope_id, "
        "current_envelope_id, delivery_generation, state, staged_payload, transition_at, created_at) "
        "VALUES (%s, %s, %s, %s, 1, 'prepared', %s::jsonb, now() - interval '1 minute', now())",
        (receipt_id, session_id, envelope_id, envelope_id, json.dumps(payload)),
    )
    return {"receipt_id": receipt_id}


def receipt_state(home: Path, session_id: str, envelope_id: str) -> dict[str, Any]:
    row = _database(home).fetchone(
        "SELECT session_id::text, state, delivery_generation, staged_payload "
        "FROM hook_receipt_effects WHERE session_id = %s AND current_envelope_id = %s",
        (session_id, envelope_id),
    )
    if row is None:
        return {}
    return {**row, "staged_payload": _decode_jsonb(row["staged_payload"])}


def receipt_budgets(home: Path, envelope_id: str) -> dict[str, Any]:
    rows = _database(home).fetchall(
        """
        SELECT receipt.session_id::text, receipt.original_envelope_id,
               receipt.current_envelope_id, receipt.state, receipt.delivery_generation,
               budget.execution_num, budget.count
        FROM hook_receipt_effects AS receipt
        LEFT JOIN hook_force_continue_budgets AS budget ON budget.session_id = receipt.session_id
        WHERE receipt.original_envelope_id = %s
        ORDER BY receipt.session_id, receipt.receipt_id, budget.execution_num
        """,
        (envelope_id,),
    )
    return {"rows": rows}


def latest_message(home: Path, session_id: str) -> dict[str, Any]:
    row = _database(home).fetchone(
        """
        SELECT id, delivered_at FROM inter_session_messages
        WHERE to_session = %s ORDER BY sent_at DESC LIMIT 1
        """,
        (session_id,),
    )
    if row is None:
        return {"message_id": None, "delivered_at": None}
    delivered = row["delivered_at"]
    return {
        "message_id": str(row["id"]),
        "delivered_at": None if delivered is None else delivered.isoformat(),
    }


def channel(home: Path, channel_type: str, name: str) -> dict[str, Any]:
    from datetime import UTC, datetime

    from gobby.communications.models import ChannelConfig
    from gobby.storage.communications import LocalCommunicationsStore

    now = datetime.now(UTC)
    store = LocalCommunicationsStore(_database(home), machine_id=_machine_id(home))
    store.create_channel(
        ChannelConfig(
            id="",
            channel_type=channel_type,
            name=name,
            enabled=True,
            config_json={},
            created_at=now,
            updated_at=now,
        )
    )
    config(home, "communications.enabled=true")
    return {"channel": name}


def inbound_state(home: Path, name: str) -> dict[str, Any]:
    row = _database(home).fetchone(
        """
        SELECT count(*) AS n FROM comms_messages m JOIN comms_channels c ON c.id = m.channel_id
        WHERE c.name = %s AND m.direction = 'inbound'
        """,
        (name,),
    )
    return {"stored": int(row["n"]) if row is not None else 0}


def config(home: Path, *assignments: str) -> dict[str, Any]:
    from gobby.storage.config_mutations import ConfigMutations, ConfigPatch

    values: dict[str, object] = {}
    for assignment in assignments:
        key, _, raw = assignment.partition("=")
        values[key] = json.loads(raw)
    mutations = ConfigMutations(_database(home))
    result = mutations.patch(
        expected_revision=mutations.repository.current_revision(),
        patch=ConfigPatch(values=values),
    )
    return {"revision": result.revision}


def credentials(home: Path, provider: str = "claude", agent_depth: str = "0") -> dict[str, Any]:
    import uuid

    from gobby.storage.agents import LocalAgentRunManager
    from gobby.storage.auth import AuthStore
    from gobby.utils.break_glass import break_glass_path, ensure_break_glass_credential
    from gobby.utils.local_token import issue_agent_api_token, read_managed_signing_key

    db = _database(home)
    machine = _machine_id(home)
    signing_key = read_managed_signing_key(home / "bootstrap.yaml")
    if signing_key is None:
        raise RuntimeError("the daemon's signing key is missing")
    owner = db.fetchone("SELECT owner_user_id FROM machines WHERE id = %s", (machine,))
    if owner is None or owner["owner_user_id"] is None:
        raise RuntimeError("the harness machine has no owner")
    user_id = str(owner["owner_user_id"])
    # The session every case's hook body names, registered so its hooks reach the route.
    external_id = str(uuid.uuid4())
    hook_session = session(home, external_id, agent_depth, provider)["session_id"]
    run = LocalAgentRunManager(db).create(
        parent_session_id=hook_session, provider=provider, prompt="synthetic hook auth"
    )

    def bearer(run_id: str) -> str:
        return issue_agent_api_token(
            signing_key,
            agent_run_id=run_id,
            session_id=hook_session,
            project_id=PROJECT_ID,
            machine_id=machine,
        )

    session_cookie, _ = AuthStore(db).create_session(user_id)
    # The backend tests write the credential file themselves; the worker start creates none.
    ensure_break_glass_credential(home)
    inactive_run_id = str(uuid.uuid4())
    return {
        "user_id": user_id,
        "machine_id": machine,
        "run_id": run.id,
        "inactive_run_id": inactive_run_id,
        "external_id": external_id,
        "session_id": hook_session,
        "project_id": PROJECT_ID,
        "bearer": bearer(run.id),
        "inactive_bearer": bearer(inactive_run_id),
        "session_cookie": session_cookie,
        "break_glass": break_glass_path(home).read_text(encoding="utf-8").strip(),
    }


def unresolved_run(home: Path) -> dict[str, Any]:
    import hashlib
    import uuid
    from datetime import UTC, datetime, timedelta

    from gobby.storage.agents import LocalAgentRunManager

    parent = session(home, str(uuid.uuid4()))["session_id"]
    runs = LocalAgentRunManager(_database(home))
    run = runs.create(
        parent_session_id=parent, provider="claude", prompt="synthetic unresolved run"
    )
    runs.start(run.id)
    # An hour before any bind, so every generation's barrier counts it as residue.
    stamped = datetime.now(UTC) - timedelta(hours=1)
    envelope_id = f"n-{int(stamped.timestamp() * 1000)}-{uuid.uuid4()}"
    envelope = {
        "schema_version": 1,
        "enqueued_at": stamped.isoformat(),
        "critical": False,
        "response_capability": "hook-response.v1",
        "hook_type": "Notification",
        "source": "claude",
        "input_data": {
            "machine_id": _machine_id(home),
            "message": CONTENT,
            "terminal_context": {"gobby_agent_run_id": run.id},
        },
        "headers": {},
    }
    marker = {
        "envelope_id": envelope_id,
        "status": "processing",
        "lease_expires_at": (datetime.now(UTC) + timedelta(days=1)).isoformat(),
    }
    inbox = home / "hooks" / "inbox"
    processed = inbox / "processed"
    processed.mkdir(parents=True, exist_ok=True)
    digest = hashlib.sha256(envelope_id.encode("utf-8")).hexdigest()
    (processed / f"{digest}.json").write_text(json.dumps(marker), encoding="utf-8")
    (inbox / f"{envelope_id}.json").write_text(json.dumps(envelope), encoding="utf-8")
    return {"run_id": run.id, "envelope_id": envelope_id}


def run_state(home: Path, run_id: str) -> dict[str, Any]:
    row = _database(home).fetchone("SELECT status FROM agent_runs WHERE id = %s", (run_id,))
    return {"status": None if row is None else row["status"]}


def cron_job(home: Path, name: str) -> dict[str, Any]:
    from datetime import UTC, datetime, timedelta

    from gobby.storage.cron import CronJobStorage

    storage = CronJobStorage(_database(home))
    job = storage.create_job(
        project_id=PROJECT_ID,
        name=name,
        schedule_type="interval",
        action_type="handler",
        action_config={"handler": "synthetic.manual"},
        interval_seconds=3600,
    )
    storage.update_job(job.id, next_run_at=datetime.now(UTC) + timedelta(days=1))
    return {"job_id": job.id}


def cron_runs(home: Path) -> dict[str, Any]:
    row = _database(home).fetchone("SELECT count(*) AS n FROM cron_runs")
    return {"runs": 0 if row is None else row["n"]}


COMMANDS: dict[str, Callable[..., dict[str, Any]]] = {
    "session": session,
    "pane-session": pane_session,
    "live-wake": live_wake,
    "clear-live-wake": clear_live_wake,
    "message": message,
    "message-state": message_state,
    "grok-briefing": grok_briefing,
    "old-receipt": old_receipt,
    "receipt-state": receipt_state,
    "receipt-budgets": receipt_budgets,
    "latest-message": latest_message,
    "channel": channel,
    "inbound-state": inbound_state,
    "config": config,
    "credentials": credentials,
    "unresolved-run": unresolved_run,
    "run-state": run_state,
    "cron-job": cron_job,
    "cron-runs": cron_runs,
}


def main(argv: list[str]) -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The service wake seed requires an isolated test process")
    command, home, *args = argv
    print(json.dumps(COMMANDS[command](Path(home), *args)))


if __name__ == "__main__":
    main(sys.argv[1:])
