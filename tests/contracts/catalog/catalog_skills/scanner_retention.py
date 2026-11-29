"""Record scanner provenance, fault responses and the retention maintenance loop."""

from __future__ import annotations

import hashlib
import tempfile
from collections.abc import Callable
from importlib.metadata import version
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest.mock import patch
from zipfile import ZipFile

from clawcare.discovery import discover
from clawcare.scanner.rules import resolve_rules

from gobby.runner_maintenance.storage_hygiene import purge_deleted_skills_loop
from gobby.skills.scanner import scan_skill_content
from gobby.storage.skills import LocalSkillManager, SkillFile
from tests.contracts.catalog.catalog_skills.local_sources import README, install_result, skill_text
from tests.contracts.catalog.corpus import CapturedFailure

if TYPE_CHECKING:
    from gobby.config.runtime import RuntimeActiveBundle
    from gobby.storage.hub.protocol import HubDatabase


def scan_fixture(content: str) -> dict[str, Any]:
    ids = sorted(rule.id for rule in resolve_rules(["default"]))
    answer = scan_skill_content(content, name="synthetic-scanned-guide")
    answer.pop("scan_duration_seconds")
    return {
        **answer,
        "scanner_version": version("clawcare"),
        "rule_count": len(ids),
        "rule_ids_sha256": hashlib.sha256("\n".join(ids).encode()).hexdigest(),
    }


def scanner_boundary() -> None:
    """The recorder scripts failures before ClawCare discovery."""


def scan_fault(route: Callable[..., dict[str, Any]], fault: str) -> dict[str, Any]:
    def faulting_discovery(*args: Any, **kwargs: Any) -> Any:
        try:
            scanner_boundary()
        except CapturedFailure as error:
            if fault == "missing":
                raise ImportError("Synthetic scanner unavailable") from error
            raise
        return discover(*args, **kwargs)

    with patch(f"{discover.__module__}.discover", side_effect=faulting_discovery):
        return route("scanner-fault", "POST", "/api/skills/scan", body={"content": "Synthetic."})


async def scan_companion(db: HubDatabase) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="synthetic-scan-source-") as directory:
        root = Path(directory)
        path = root / "fixture.zip"
        with ZipFile(path, "w") as archive:
            archive.writestr("SKILL.md", skill_text("Read the synthetic guide."))
            archive.writestr(README, "Synthetic marker: PASSWORD POST\n")
        return await install_result(db, str(path), root)


async def retention_purge(db: HubDatabase) -> dict[str, Any]:
    storage = LocalSkillManager(db)
    created: dict[str, str] = {}
    slept: list[float] = []

    async def sleep(delay: float) -> None:
        slept.append(delay)

    def capture_bundle() -> RuntimeActiveBundle:
        config = SimpleNamespace(skills=SimpleNamespace(soft_delete_retention_days=30))
        return cast("RuntimeActiveBundle", SimpleNamespace(snapshot=SimpleNamespace(active=config)))

    try:
        for label, deleted in (
            ("expired", "2025-11-30T00:00:00+00:00"),
            ("edge", "2025-12-02T00:00:00+00:00"),
            ("recent", "2025-12-31T00:00:00+00:00"),
            ("live", None),
        ):
            body = "Synthetic."
            skill = storage.create_skill_with_files(
                name=f"synthetic-retention-{label}",
                description="Synthetic retention fixture.",
                content=body,
                files=[
                    SkillFile(
                        id="",
                        skill_id="",
                        path=README,
                        file_type="reference",
                        content=body,
                        content_hash=hashlib.sha256(body.encode()).hexdigest(),
                        size_bytes=len(body),
                    )
                ],
            )
            created[label] = skill.id
            db.execute("UPDATE skills SET deleted_at = %s WHERE id = %s", (deleted, skill.id))
            db.execute(
                "UPDATE skill_files SET deleted_at = %s WHERE skill_id = %s", (deleted, skill.id)
            )

        await purge_deleted_skills_loop(
            db,
            lambda: len(slept) >= 2,
            capture_bundle=capture_bundle,
            startup_delay_seconds=3,
            interval_seconds=17,
            sleep=sleep,
        )
        return {
            "sleep": slept,
            "surviving_skills": [
                label
                for label, skill_id in created.items()
                if db.fetchone("SELECT 1 FROM skills WHERE id = %s", (skill_id,)) is not None
            ],
            "surviving_companions": [
                label
                for label, skill_id in created.items()
                if db.fetchone("SELECT 1 FROM skill_files WHERE skill_id = %s", (skill_id,))
                is not None
            ],
        }
    finally:
        if created:
            db.execute("DELETE FROM skills WHERE id = ANY(%s)", (list(created.values()),))
