"""Replay targets for the catalog_skills in-process cases.

The isolated daemon has no fault seam and src/ takes no test switch, so the fault, slow-work and
path traversal cases run the real skills router and the real gobby-skills registry in process,
on the test hub database. Each target seeds the rows the case names, with fixed ids, runs one
request or tool call, reads back the state of those rows and deletes them, so a case answers the
same whatever ran before it.

Two seams carry the captured collaborators a case names:

- ``db_call``: every database access of the router's and the registry's storage first calls it
  with the access's name (the storage gets a database wrapper, ``_SeamDatabase``). A capture with
  an ``error`` fails the first access, the unexpected fault; a capture without one logs the
  accesses the request path runs inline.
- ``hub_call``: every call into the hub manager passes through it, so a hub fault needs no hub.

Real collaborators are captured by their own module attribute where Python calls one: the
companion-file delete (``gobby.storage.skills._files:utc_now``), the bundled restore, the
scanner and the source fetch of an update.
"""

from __future__ import annotations

import asyncio
import uuid
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from functools import partial
from types import SimpleNamespace
from typing import Any, cast

from fastapi import FastAPI
from fastapi.testclient import TestClient

from gobby.mcp_proxy.tools.skills import create_skills_registry
from gobby.servers.routes.skills import create_skills_router
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.skills import LocalSkillManager
from tests.contracts.catalog.catalog_skills.consumer_targets import project_targets
from tests.contracts.catalog.catalog_skills.hub_sources import hub_http, hub_stub
from tests.contracts.catalog.catalog_skills.local_sources import github_source, zip_source
from tests.contracts.catalog.catalog_skills.scanner_retention import (
    retention_purge,
    scan_companion,
    scan_fault,
    scan_fixture,
)

ID_NAMESPACE = uuid.UUID("9d4c2b1a-6e5f-4a3b-8c7d-0e1f2a3b4c5d")
SEEDED_AT = "2026-01-01T00:00:00+00:00"
RUNTIME_LABEL = "<set at runtime>"
# Every skill a case seeds or creates is named under this prefix.
NAME_PREFIX = "syn-inproc-"
RUNTIME_FIELDS = frozenset({"created_at", "updated_at", "deleted_at", "timestamp"})


def db_call(operation: str) -> None:
    """The seam every in-process skills database access passes first; a capture fails it."""


def hub_call(operation: str) -> None:
    """The seam every in-process hub manager call passes; no case reaches a real hub."""
    raise RuntimeError(f"no hub is configured in process ({operation})")


@dataclass(eq=False)
class _SeamDatabase:
    """A hub database whose every method passes ``db_call`` before it runs.

    Its one field is a fixed name, so a captured call that receives the database logs that name.
    """

    name: str = "in-process skills database"

    def bind(self, inner: HubDatabase) -> _SeamDatabase:
        self._inner = inner
        return self

    def __getattr__(self, name: str) -> Any:
        if name == "_inner":
            raise AttributeError(name)
        attribute = getattr(self._inner, name)
        if not callable(attribute):
            return attribute

        def seamed(*args: Any, **kwargs: Any) -> Any:
            db_call(name)
            return attribute(*args, **kwargs)

        return seamed


class _SeamHubManager:
    """A hub manager whose every call passes ``hub_call``."""

    def __getattr__(self, name: str) -> Callable[..., Any]:
        def seamed(*args: Any, **kwargs: Any) -> Any:
            hub_call(name)
            raise RuntimeError(f"no hub is configured in process ({name})")

        return seamed


def fixed_id(label: str) -> str:
    """The fixed id a case's label names."""
    return str(uuid.uuid5(ID_NAMESPACE, label))


def _labelled(value: Any, labels: Mapping[str, str]) -> Any:
    """``value`` with each seeded id replaced by its label and each runtime instant labelled."""
    if isinstance(value, Mapping):
        return {
            str(key): (
                RUNTIME_LABEL
                if key in RUNTIME_FIELDS and isinstance(item, str) and item != SEEDED_AT
                else _labelled(item, labels)
            )
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [_labelled(item, labels) for item in value]
    if isinstance(value, str):
        for raw, label in labels.items():
            value = value.replace(raw, label)
    return value


class _Seeded:
    """The skills and companion files one case seeds, and their labels."""

    def __init__(self, db: HubDatabase, case: str, skills: Sequence[Mapping[str, Any]]) -> None:
        self.db = db
        self.ids: list[str] = []
        self.labels: dict[str, str] = {}
        for spec in skills:
            label = str(spec["label"])
            skill_id = fixed_id(f"{case}/{label}")
            self.ids.append(skill_id)
            self.labels[skill_id] = f"skill:{label}"
            db.execute(
                "INSERT INTO skills (id, name, description, content, version, source_type,"
                " source_path, metadata, deleted_at, created_at, updated_at)"
                " VALUES (%s, %s, %s, %s, %s, %s, %s, NULL, NULL, %s, %s)",
                (
                    skill_id,
                    str(spec["name"]),
                    str(spec.get("description", "Synthetic in-process skill.")),
                    str(spec.get("content", "# Synthetic\n\nStep one.\n")),
                    spec.get("version", "1.0.0"),
                    spec.get("source_type", "local"),
                    spec.get("source_path"),
                    SEEDED_AT,
                    SEEDED_AT,
                ),
            )
            for path in spec.get("files", []):
                file_id = fixed_id(f"{case}/{label}/{path}")
                db.execute(
                    "INSERT INTO skill_files (id, skill_id, path, file_type, content,"
                    " content_hash, size_bytes, created_at, updated_at)"
                    " VALUES (%s, %s, %s, 'reference', 'Read me.', %s, 8, %s, %s)",
                    (file_id, skill_id, path, "0" * 64, SEEDED_AT, SEEDED_AT),
                )

    def state(self) -> list[dict[str, Any]]:
        """Each seeded skill's state after the call: its label, deletion and live files."""
        rows = []
        for skill_id in self.ids:
            row = self.db.fetchone(
                "SELECT description, content, version, deleted_at IS NOT NULL AS deleted,"
                " updated_at <> created_at AS touched FROM skills WHERE id = %s",
                (skill_id,),
            )
            files = self.db.fetchall(
                "SELECT path FROM skill_files WHERE skill_id = %s AND deleted_at IS NULL"
                " ORDER BY path",
                (skill_id,),
            )
            rows.append(
                {
                    "skill": self.labels[skill_id],
                    "row": dict(row) if row is not None else None,
                    "live_files": [str(item["path"]) for item in files],
                }
            )
        return rows

    def remove(self) -> None:
        """Delete the seeded rows and any skill the call created under the family's prefix."""
        created = self.db.fetchall("SELECT id FROM skills WHERE name LIKE %s", (f"{NAME_PREFIX}%",))
        for skill_id in {*self.ids, *(str(row["id"]) for row in created)}:
            self.db.execute("DELETE FROM skill_files WHERE skill_id = %s", (skill_id,))
            self.db.execute("DELETE FROM skills WHERE id = %s", (skill_id,))


@contextmanager
def _seeded(db: HubDatabase, case: str, skills: Sequence[Mapping[str, Any]]) -> Iterator[_Seeded]:
    seeded = _Seeded(db, case, skills)
    try:
        yield seeded
    finally:
        seeded.remove()


def _route_app(db: HubDatabase) -> FastAPI:
    seam = cast(HubDatabase, _SeamDatabase().bind(db))
    server = SimpleNamespace(
        skill_manager=LocalSkillManager(seam),
        hub_manager=_SeamHubManager(),
        services=SimpleNamespace(websocket_server=None, database=seam),
    )
    app = FastAPI()
    app.include_router(create_skills_router(cast(Any, server)))
    return app


def route_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    """The ``http_route`` target: one request to the real skills router on ``db``."""

    def http_route(
        case: str,
        method: str,
        path: str,
        *,
        skills: Sequence[Mapping[str, Any]] = (),
        query: Mapping[str, Any] | None = None,
        body: Any = None,
    ) -> dict[str, Any]:
        with _seeded(db, case, skills) as seeded:
            for skill_id, label in seeded.labels.items():
                path = path.replace(f"@{label}@", skill_id)
            client = TestClient(_route_app(db), raise_server_exceptions=False)
            response = client.request(method, path, params=dict(query or {}), json=body)
            try:
                answer: Any = response.json()
            except ValueError:
                answer = response.text
            return {
                "status": response.status_code,
                "body": _labelled(answer, seeded.labels),
                "state": seeded.state(),
            }

    return {"http_route": http_route}


async def _tool_call(db: HubDatabase, tool: str, arguments: Mapping[str, Any]) -> Any:
    registry = create_skills_registry(
        cast(HubDatabase, _SeamDatabase().bind(db)),
        hub_manager=cast(Any, _SeamHubManager()),
    )
    return await registry.call(tool, dict(arguments))


def mcp_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    """The ``mcp_tool`` target: one call of a real gobby-skills tool on ``db``."""

    def mcp_tool(
        case: str,
        tool: str,
        arguments: Mapping[str, Any],
        *,
        skills: Sequence[Mapping[str, Any]] = (),
    ) -> dict[str, Any]:
        with _seeded(db, case, skills) as seeded:
            resolved = {
                key: next(
                    (sid for sid, label in seeded.labels.items() if value == f"@{label}@"), value
                )
                for key, value in arguments.items()
            }
            answer = asyncio.run(_tool_call(db, tool, resolved))
            return {"result": _labelled(answer, seeded.labels), "state": seeded.state()}

    return {"mcp_tool": mcp_tool}


def all_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    """Every target the family's cases name."""
    routes = route_targets(db)
    return {
        **routes,
        **mcp_targets(db),
        **project_targets(db),
        "github_source": partial(github_source, db),
        "zip_source": partial(zip_source, db),
        "hub_http": partial(hub_http, db),
        "hub_stub": partial(hub_stub, db),
        "scan_fixture": scan_fixture,
        "scan_fault": partial(scan_fault, routes["http_route"]),
        "scan_companion": partial(scan_companion, db),
        "retention_purge": partial(retention_purge, db),
    }
