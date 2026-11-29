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
  database and prints ``{"revision"}``.

It refuses unless the test guard is set and ``GOBBY_E2E_ISOLATED_HOME`` names the same home.
"""

from __future__ import annotations

import json
import os
import sys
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


def session(home: Path, external_id: str, agent_depth: str = "0") -> dict[str, Any]:
    from gobby.storage.sessions import SessionManager

    db = _database(home)
    registered = SessionManager(db).register(
        external_id=external_id,
        machine_id=_machine_id(home),
        source="claude",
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


COMMANDS = {
    "session": session,
    "pane-session": pane_session,
    "live-wake": live_wake,
    "message": message,
    "message-state": message_state,
    "latest-message": latest_message,
    "channel": channel,
    "inbound-state": inbound_state,
    "config": config,
}


def main(argv: list[str]) -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The service wake seed requires an isolated test process")
    command, home, *args = argv
    print(json.dumps(COMMANDS[command](Path(home), *args)))


if __name__ == "__main__":
    main(sys.argv[1:])
