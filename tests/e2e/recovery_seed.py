"""Seeds and snapshots for the recovery crash-point corpus (plan 3.8).

``seed`` writes one case's rows, inbox envelopes and processing markers into an isolated run
database and temporary home, writes ``<home>/recovery-park.json``, and for the Rust leg routes
the startup-progress row native in ``<home>/bootstrap.yaml``. It prints
``{"tables": [...], "seeded": <snapshot>}``. ``snapshot`` prints the same snapshot of the case's
tables and the inbox. Rows are written through the storage managers; the only agent name is a
synthetic one. Every timestamp is relative to the moment of seeding, and the snapshot holds no
timestamp, so two recordings of one case compare equal.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import uuid
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

PROJECT_ID = "00000000-0000-0000-0000-000000000e2e"
# Each seeded identity is derived from the case name and its label, so it is fixed per case.
ID_NAMESPACE = uuid.UUID("5f1d2c9e-6a43-4b8e-9c41-0b6a6e7f3d21")
PARK_FILE = "recovery-park.json"
ENVELOPES_FILE = "recovery-envelopes.json"
INBOX = Path("hooks") / "inbox"


def _seeded_id(case: dict[str, Any], label: str) -> str:
    return str(uuid.uuid5(ID_NAMESPACE, f"{case['name']}/{label}"))


def _database(url: str) -> Any:
    from gobby.storage.hub.postgres import PostgresHubDatabase

    return PostgresHubDatabase(url)


def _machine_id() -> str:
    from gobby.utils.machine_id import get_machine_id

    machine_id = get_machine_id()
    if not machine_id:
        raise RuntimeError("the temporary home names no machine id")
    return machine_id


def _seed_runs(db: Any, case: dict[str, Any], now: datetime) -> None:
    from gobby.storage.agents import LocalAgentRunManager
    from gobby.storage.sessions import SessionManager

    runs = case["seed"]["runs"]
    if not runs:
        return
    machine_id = _machine_id()
    parent = SessionManager(db).register(
        external_id=f"r3-parent-{case['name']}",
        machine_id=machine_id,
        source="claude",
        project_id=PROJECT_ID,
    )
    manager = LocalAgentRunManager(db)
    for run in runs:
        run_id = _seeded_id(case, run["label"])
        manager.create(
            parent_session_id=parent.id,
            provider="claude",
            prompt="r3 recovery probe",
            agent_name=run["agent_name"],
            run_id=run_id,
            resume_metadata_json=run["resume_metadata"] or None,
            machine_id=machine_id,
        )
        if run["status"] in {"running", "success"}:
            manager.start(run_id)
        if run["status"] == "success":
            manager.complete(run_id)
        aged = now - timedelta(minutes=run["age_minutes"])
        db.execute(
            "UPDATE agent_runs SET created_at = %s, updated_at = %s WHERE id = %s",
            (aged, aged, run_id),
        )


def _seed_envelopes(home: Path, case: dict[str, Any], now: datetime) -> None:
    inbox = home / INBOX
    processed = inbox / "processed"
    processed.mkdir(parents=True, exist_ok=True)
    now_ms = int(now.timestamp() * 1000)
    labels: dict[str, str] = {}
    for spec in case["seed"]["envelopes"]:
        envelope_id = f"n-{now_ms + spec['offset_ms']}-{_seeded_id(case, spec['label'])}"
        input_data: dict[str, Any] = {"machine_id": _machine_id(), "message": "r3 recovery probe"}
        if spec["run"] is not None:
            input_data["terminal_context"] = {"gobby_agent_run_id": _seeded_id(case, spec["run"])}
        body = {
            "schema_version": 1,
            "hook_type": spec["hook_type"],
            "input_data": input_data,
            "source": "claude",
            "critical": False,
            "enqueued_at": now.isoformat(),
            "response_capability": spec["response_capability"],
            "headers": {},
        }
        (inbox / f"{envelope_id}.json").write_text(json.dumps(body), encoding="utf-8")
        marker = spec["marker"]
        if marker is not None:
            digest = hashlib.sha256(envelope_id.encode("utf-8")).hexdigest()
            expires = now + timedelta(seconds=marker["lease_seconds"])
            record = {
                "envelope_id": envelope_id,
                "status": marker["status"],
                "lease_expires_at": expires.isoformat(),
            }
            (processed / f"{digest}.json").write_text(json.dumps(record), encoding="utf-8")
        labels[spec["label"]] = envelope_id
    (home / ENVELOPES_FILE).write_text(json.dumps(labels), encoding="utf-8")


def _native_row(home: Path) -> None:
    from gobby.config.bootstrap_io import update_bootstrap_yaml

    def route(data: dict[str, Any]) -> None:
        data.setdefault("front_door", {}).setdefault("routes", {})["startup_progress"] = "native"

    update_bootstrap_yaml(home / "bootstrap.yaml", route)


def _run_rows(db: Any, case: dict[str, Any]) -> list[dict[str, Any]]:
    rows = []
    for run in sorted(case["seed"]["runs"], key=lambda run: run["label"]):
        row = db.fetchone(
            """
            SELECT status, terminal_reason, error, pending_terminal_action, terminal_id,
                   resume_metadata_json
            FROM agent_runs WHERE id = %s
            """,
            (_seeded_id(case, run["label"]),),
        )
        if row is None:
            rows.append({"label": run["label"], "present": False})
            continue
        metadata = row["resume_metadata_json"] or {}
        if isinstance(metadata, str):
            metadata = json.loads(metadata)
        rows.append(
            {
                "label": run["label"],
                "present": True,
                "status": row["status"],
                "terminal_reason": row["terminal_reason"],
                "error": row["error"],
                "pending_terminal_action": row["pending_terminal_action"],
                "has_terminal": row["terminal_id"] is not None,
                "reconciliation_pending": metadata.get("reconciliation_pending") is True,
            }
        )
    return rows


def _inbox(home: Path) -> dict[str, Any]:
    """The inbox by seeded label: pending files, processed markers and quarantined files."""
    inbox = home / INBOX
    try:
        labels: dict[str, str] = json.loads((home / ENVELOPES_FILE).read_text(encoding="utf-8"))
    except FileNotFoundError:
        labels = {}
    by_id = {envelope_id: label for label, envelope_id in labels.items()}
    by_digest = {
        hashlib.sha256(envelope_id.encode("utf-8")).hexdigest(): label
        for envelope_id, label in by_id.items()
    }

    def files(directory: Path) -> list[Path]:
        if not directory.is_dir():
            return []
        return [path for path in directory.iterdir() if path.is_file()]

    pending = sorted(by_id.get(path.stem, "unseeded") for path in files(inbox))
    processed: dict[str, str] = {}
    for path in files(inbox / "processed"):
        try:
            record = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            record = {}
        status = record.get("status") if isinstance(record, dict) else None
        processed[by_digest.get(path.stem, "unseeded")] = str(status)
    quarantined: dict[str, str] = {}
    for path in files(inbox / "quarantine"):
        if path.name.endswith(".meta.json"):
            continue
        try:
            meta = json.loads(path.with_name(f"{path.name}.meta.json").read_text(encoding="utf-8"))
        except (OSError, ValueError):
            meta = {}
        reason = meta.get("reason") if isinstance(meta, dict) else None
        quarantined[by_id.get(path.stem, "unseeded")] = str(reason)
    return {"pending": pending, "processed": processed, "quarantined": quarantined}


def snapshot(db: Any, home: Path, case: dict[str, Any]) -> dict[str, Any]:
    tables: dict[str, Any] = {}
    if "agent_runs" in case["tables"]:
        tables["agent_runs"] = _run_rows(db, case)
    return {"tables": tables, "inbox": _inbox(home)}


def seed(db: Any, home: Path, case: dict[str, Any], leg: str) -> dict[str, Any]:
    now = datetime.now(UTC)
    _seed_runs(db, case, now)
    _seed_envelopes(home, case, now)
    point = case["point"]
    # A kill case parks at its point, and the test kills the parked worker.
    actions = {"kill": "park", "raise": "raise"}
    park = (
        {"step": point["step"], "action": actions[point["kind"]]} if point["kind"] != "none" else {}
    )
    (home / PARK_FILE).write_text(json.dumps(park), encoding="utf-8")
    if leg == "rust":
        _native_row(home)
    return {"tables": case["tables"], "seeded": snapshot(db, home, case)}


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The recovery seed requires an isolated test process")
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=("seed", "snapshot"))
    parser.add_argument("--database-url", required=True)
    parser.add_argument("--home", type=Path, required=True)
    parser.add_argument("--case", type=Path, required=True)
    parser.add_argument("--leg", choices=("python", "rust"), default="python")
    args = parser.parse_args()
    case = json.loads(args.case.read_text(encoding="utf-8"))
    db = _database(args.database_url)
    if args.command == "seed":
        result = seed(db, args.home, case, args.leg)
    else:
        result = snapshot(db, args.home, case)
    sys.stdout.write(json.dumps(result) + "\n")


if __name__ == "__main__":
    main()
