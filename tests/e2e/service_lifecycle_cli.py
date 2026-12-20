"""Run the operator CLI against a full-daemon harness home and record what it sent.

``service_lifecycle_cli.py <args...>`` runs ``gobby <args...>`` with ``GOBBY_HOME`` naming the
harness home. Every ``httpx.post`` and ``httpx.get`` the CLI makes appends ``{"kind": "post"``
or ``"get", "path", "status"}`` to ``<home>/service-cli.jsonl``, with ``"gated"`` on a 503 telling
whether the body is the front door's admission refusal, and the native signal stop appends ``{"kind": "signal_stop"}``
before it runs. Managed service starts are skipped, as the isolated test hub needs none. A start
half reports no missing install dependency (Node.js and the like belong to ``gobby install``, not
to the daemon lifecycle), and its direct launch appends ``{"kind": "start_launch"}`` instead of
starting a daemon the harness does not own. The script refuses unless the test guard is set and ``GOBBY_E2E_ISOLATED_HOME`` names the same home,
so the CLI can reach only the harness's daemon.
"""

from __future__ import annotations

import json
import os
import sys
from collections.abc import Callable
from pathlib import Path
from typing import Any
from unittest.mock import patch
from urllib.parse import urlsplit

CLI_LOG = "service-cli.jsonl"


def _append(home: Path, record: dict[str, Any]) -> None:
    with (home / CLI_LOG).open("a", encoding="utf-8") as log:
        log.write(json.dumps(record) + "\n")


def main(argv: list[str]) -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The service lifecycle CLI requires an isolated test process")
    home = Path(os.environ["GOBBY_HOME"])
    if os.environ.get("GOBBY_E2E_ISOLATED_HOME") != str(home):
        raise RuntimeError("GOBBY_E2E_ISOLATED_HOME must name the harness home")

    import httpx

    from gobby.cli import cli, daemon_lifecycle
    from gobby.cli._daemon_services import ServiceStartResult
    from gobby.cli.utils_shutdown import stop_daemon

    def recorded(kind: str, send: Callable[..., httpx.Response]) -> Callable[..., httpx.Response]:
        def call(url: str, *args: Any, **kwargs: Any) -> httpx.Response:
            path = urlsplit(url).path
            try:
                response = send(url, *args, **kwargs)
            except httpx.HTTPError as exc:
                _append(home, {"kind": kind, "path": path, "error": repr(exc)})
                raise
            record: dict[str, Any] = {"kind": kind, "path": path, "status": response.status_code}
            if response.status_code == 503:
                try:
                    body = response.json()
                except ValueError:
                    body = None
                backend = body.get("backend") if isinstance(body, dict) else None
                record["gated"] = isinstance(backend, dict) and "admission" in backend
            _append(home, record)
            return response

        return call

    def recorded_signal_stop(*args: Any, **kwargs: Any) -> bool:
        _append(home, {"kind": "signal_stop"})
        return stop_daemon(*args, **kwargs)

    def recorded_launch(*args: Any, **kwargs: Any) -> None:
        _append(home, {"kind": "start_launch"})
        claim = args[0] if args else kwargs.get("claim")
        if claim is not None:
            claim.release()

    skipped = ServiceStartResult("skipped", "e2e: the isolated test hub needs no managed services")
    with (
        patch.object(httpx, "post", recorded("post", httpx.post)),
        patch.object(httpx, "get", recorded("get", httpx.get)),
        patch.object(daemon_lifecycle, "stop_daemon_util", recorded_signal_stop),
        patch("gobby.cli.daemon_start._services_start", return_value=skipped),
        patch("gobby.cli.daemon_start._start_dependency_errors", return_value=[]),
        patch("gobby.cli.daemon_start._launch_direct_runner", recorded_launch),
        # The restart preflight's Docker health check: the isolated hub has no managed services.
        patch("gobby.cli.service_preflight.managed_services_refusal", return_value=None),
    ):
        cli(argv, prog_name="gobby")


if __name__ == "__main__":
    main(sys.argv[1:])
