"""Record Python's startup-progress bodies and startup content order for the native port.

The progress recording renders GET /startup-progress through Python's route with a fixed
tracker and clock, byte for byte, plus the front door's refusal body as refusal_gate
serializes it. The content recording is init_startup_content's callee order with recording
callees. No database, no daemon.
Run from the checkout root; `--check` prints a diff and writes nothing.
"""

from __future__ import annotations

import argparse
import difflib
import json
import sys
from contextlib import ExitStack
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
PROGRESS_PATH = ROOT / "tests" / "contracts" / "startup_progress.json"
CONTENT_PATH = ROOT / "tests" / "contracts" / "startup_content.json"

# The native row replaces each error text with a fixed text, so only these fields are
# compared by type instead of by value.
SANITIZED_FIELDS = ["errors[].error"]

# A verify refusal's one fixed public reason, and a front door target as SocketAddr's
# Display writes it (front_door/mod.rs `target: SocketAddr`; claims.rs refusal_gate).
REFUSAL_REASON = "database schema does not match this binary; see the daemon log"
REFUSAL_TARGET = "127.0.0.1:1"

# Every step and subsystem name below is a public step name: the hub step or an
# initialize phase id. Only error texts carry quoting characters.
PROGRESS_INPUTS: list[tuple[str, dict[str, Any]]] = [
    (
        "starting",
        {
            "completed": [],
            "scheduled": [],
            "errors": [],
            "done": False,
            "elapsed_raw": 1.24,
            "recovery_ready": False,
        },
    ),
    (
        "steps_and_error",
        {
            "completed": ["PostgreSQL hub initialized", "storage_and_config"],
            "scheduled": ["runtime_services"],
            "errors": [{"subsystem": "config_runtime", "error": "config runtime unavailable"}],
            "done": False,
            "elapsed_raw": 3.05,
            "recovery_ready": False,
        },
    ),
    (
        "done_recovery_ready",
        {
            "completed": [
                "PostgreSQL hub initialized",
                "storage_and_config",
                "content_refusal",
                "startup_content",
                "config_runtime",
            ],
            "scheduled": ["runtime_services"],
            "errors": [],
            "done": True,
            "elapsed_raw": 2.25,
            "recovery_ready": True,
        },
    ),
    (
        "error_text_encoding",
        {
            "completed": ["PostgreSQL hub initialized"],
            "scheduled": [],
            "errors": [
                {
                    "subsystem": "storage_and_config",
                    "error": 'quote " backslash \\ newline\nnon-ASCII café',
                }
            ],
            "done": False,
            "elapsed_raw": 0.5,
            "recovery_ready": False,
        },
    ),
]


def render_progress(inputs: dict[str, Any]) -> dict[str, Any]:
    """Render one case through Python's startup-progress route and return its response."""
    from fastapi import APIRouter, FastAPI
    from fastapi.testclient import TestClient

    import gobby.runner_lifecycle_startup as startup
    from gobby.servers.routes.admin._health import register_health_routes

    with patch.object(startup, "time", SimpleNamespace(monotonic=lambda: 0.0)):
        tracker = startup.StartupTracker()
    for step in inputs["completed"]:
        tracker.complete(step)
    for step in inputs["scheduled"]:
        tracker.schedule(step)
    for entry in inputs["errors"]:
        tracker.error(entry["subsystem"], entry["error"])
    if inputs["done"]:
        tracker.finish()

    server: Any = SimpleNamespace(
        services=SimpleNamespace(restart_recovery_ready=inputs["recovery_ready"])
    )
    router = APIRouter()
    register_health_routes(router, server)
    app = FastAPI()
    app.include_router(router)
    clock = SimpleNamespace(monotonic=lambda: inputs["elapsed_raw"])
    with (
        patch("gobby.runner_lifecycle.get_startup_tracker", return_value=tracker),
        patch.object(startup, "time", clock),
        TestClient(app) as client,
    ):
        response = client.get("/startup-progress")
    return {
        "status": response.status_code,
        "content_type": response.headers["content-type"],
        "body_bytes": response.content.decode("utf-8"),
    }


def refused_response() -> dict[str, Any]:
    """The front door's typed refusal 503, keys in refusal_gate's order, compact."""
    body = {
        "error": "backend_refused",
        "status": "unavailable",
        "backend": {"state": "refused", "refusal": REFUSAL_REASON, "target": REFUSAL_TARGET},
    }
    return {
        "status": 503,
        "content_type": "application/json",
        "retry_after": "1",
        "body_bytes": json.dumps(body, separators=(",", ":"), ensure_ascii=False),
    }


def build_progress_corpus() -> dict[str, Any]:
    cases: list[dict[str, Any]] = [
        {"name": name, "source": "python", "inputs": inputs, "response": render_progress(inputs)}
        for name, inputs in PROGRESS_INPUTS
    ]
    cases.append(
        {
            "name": "refused_503",
            "source": "gdaemon",
            "inputs": {"reason": REFUSAL_REASON, "target": REFUSAL_TARGET},
            "response": refused_response(),
        }
    )
    return {
        "schema": "startup-progress-corpus",
        "schema_version": 1,
        "route": "GET /api/admin/startup-progress",
        "python_source": "src/gobby/servers/routes/admin/_health.py:393-410",
        "recorder": "scripts/port/record_startup_progress.py",
        "sanitized_fields": SANITIZED_FIELDS,
        "cases": cases,
    }


def record_content_order(dev_mode: bool) -> list[str]:
    """Run init_startup_content with recording callees and return their call order."""
    from gobby.runner_init.storage import init_startup_content

    calls: list[str] = []

    def recorder(name: str, result: object = None) -> object:
        """A callee that appends its name, and the dev_mode keyword when it gets one."""

        def fake(*_args: object, **kwargs: object) -> object:
            calls.append(f"{name}(dev_mode={json.dumps(kwargs['dev_mode'])})" if kwargs else name)
            return result

        return fake

    synced, migrated = {"total_synced": 0}, {"success": True}
    fakes: list[tuple[str, object]] = [
        ("gobby.utils.dev.is_dev_mode", lambda _cwd: dev_mode),
        ("gobby.sync_registry.sync_bundled_content_to_db", recorder("bundled", synced)),
        ("gobby.workflows.imports.sync_imported_workflows", recorder("import")),
        ("gobby.skills.project_sync.sync_project_skills", recorder("project_skills")),
        ("gobby.sync_registry.migrate_rule_delivery_dispositions", recorder("migration", migrated)),
        ("gobby.storage.prompts.LocalPromptManager", recorder("prompt_manager")),
        ("gobby.storage.skills.LocalSkillManager", recorder("skill_manager")),
    ]
    runner: Any = SimpleNamespace(
        database=object(),
        secret_store=None,
        startup_config=SimpleNamespace(skills=SimpleNamespace(hubs={}), skill_description=None),
    )
    with ExitStack() as stack:
        for target, fake in fakes:
            stack.enter_context(patch(target, fake))
        init_startup_content(runner)
    if runner.hub_manager is None:
        raise RuntimeError("init_startup_content did not reach its hub manager")
    return calls


def build_content_corpus() -> dict[str, Any]:
    return {
        "schema": "startup-content-corpus",
        "schema_version": 1,
        "python_source": "src/gobby/runner_init/storage.py:62-91, :298-308",
        "recorder": "scripts/port/record_startup_progress.py",
        "cases": [
            {"name": name, "dev_mode": dev_mode, "calls": record_content_order(dev_mode)}
            for name, dev_mode in (("dev_on", True), ("dev_off", False))
        ],
    }


def dumps(corpus: dict[str, Any]) -> str:
    return json.dumps(corpus, indent=2, ensure_ascii=False) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0] if __doc__ else None)
    parser.add_argument("--check", action="store_true", help="diff the recordings, write nothing")
    args = parser.parse_args(argv)
    outputs = [
        (PROGRESS_PATH, dumps(build_progress_corpus())),
        (CONTENT_PATH, dumps(build_content_corpus())),
    ]
    status = 0
    for path, text in outputs:
        current = path.read_text(encoding="utf-8") if path.exists() else ""
        if current == text:
            continue
        if args.check:
            status = 1
            sys.stdout.writelines(
                difflib.unified_diff(
                    current.splitlines(keepends=True),
                    text.splitlines(keepends=True),
                    fromfile=str(path.relative_to(ROOT)),
                    tofile=f"{path.relative_to(ROOT)} (recorded)",
                )
            )
        else:
            path.write_text(text, encoding="utf-8")
            print(f"wrote {path.relative_to(ROOT)}")
    return status


if __name__ == "__main__":
    raise SystemExit(main())
