"""The service lifecycle bootstrap, plus an in-worker browser-session mint for the auth cases.

The full-daemon harness runs this script in the backend argv of the Rust leg. It installs every
directive of ``service_lifecycle_bootstrap.py`` and then wraps the HTTP serve start op: once the
worker's listener is bound, it waits for ``<home>/service-auth-mint.json`` (``{"bearer",
"user_id"}``). It then mints a browser session for that agent bearer's claims on the worker's own
authentication service, as the backend authentication tests mint one, and writes the cookie value
to ``<home>/service-auth-browser-cookie``, or the failure to ``<home>/service-auth-mint-failed``.
A browser session lives only in the process that minted it, and the gate refuses the sign-in
link's POST until the generation opens, so a pending generation's cookie can come only from here.
"""

from __future__ import annotations

import asyncio
import functools
import inspect
import json
import os
import sys
from contextlib import ExitStack
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]
MINT_REQUEST = "service-auth-mint.json"
MINTED = "service-auth-browser-cookie"
MINT_FAILED = "service-auth-mint-failed"
SERVE_OP = "start_http_serve"
POLL_SECONDS = 0.1
# The mint tasks, held so the loop does not drop them before they run.
_TASKS: set[asyncio.Task[None]] = set()


def _write_once(home: Path, name: str, text: str) -> None:
    staging = home / f".{name}.staging"
    staging.write_text(text, encoding="utf-8")
    staging.replace(home / name)


def _mint(home: Path) -> None:
    from gobby.utils.local_token import AgentApiTokenClaims, classify_agent_api_token
    from gobby.worker.gate import current_owner

    request = json.loads((home / MINT_REQUEST).read_text(encoding="utf-8"))
    service = current_owner().http_server.auth_service
    claims = classify_agent_api_token(str(request["bearer"]), service.managed_signing_key())
    if not isinstance(claims, AgentApiTokenClaims):
        raise RuntimeError(f"the mint bearer did not verify: {claims!r}")
    cookie = service.browser_sessions.create(str(request["user_id"]), claims)
    _write_once(home, MINTED, cookie)


async def _mint_when_asked(home: Path) -> None:
    while not (home / MINT_REQUEST).exists():
        await asyncio.sleep(POLL_SECONDS)
    try:
        _mint(home)
    except Exception as exc:
        _write_once(home, MINT_FAILED, repr(exc))


def _start_mint(home: Path) -> None:
    task = asyncio.get_running_loop().create_task(_mint_when_asked(home))
    _TASKS.add(task)
    task.add_done_callback(_TASKS.discard)


def _with_mint(home: Path) -> Any:
    def wrap(original: Any) -> Any:
        if inspect.iscoroutinefunction(original):

            @functools.wraps(original)
            async def serve_async(*args: Any, **kwargs: Any) -> Any:
                result = await original(*args, **kwargs)
                _start_mint(home)
                return result

            return serve_async

        @functools.wraps(original)
        def serve(*args: Any, **kwargs: Any) -> Any:
            result = original(*args, **kwargs)
            _start_mint(home)
            return result

        return serve

    return wrap


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The service auth bootstrap requires an isolated test process")
    home = Path(os.environ["GOBBY_HOME"])
    sys.path.insert(0, str(REPO))
    from tests.e2e import recovery_park_bootstrap as park
    from tests.e2e import service_lifecycle_bootstrap as lifecycle

    with ExitStack() as patches:
        lifecycle.install(home, patches)
        park.replace(lifecycle.SERVICES, SERVE_OP, _with_mint(home))
        park.main()


if __name__ == "__main__":
    main()
