"""Restart-protected cron run gate for ``gobby stop`` and ``gobby restart``.

A restart-protected cron job (the nightly memory dream) holds a lease while its
run is active: the daemon reports such runs, and the CLI refuses to stop the
daemon underneath one unless told to wait or to force the interruption.
"""

from __future__ import annotations

import time
from collections.abc import Callable
from typing import Any

import httpx

from gobby.runtime_grants.signed_request import PROTECTED_RUNS_PATH
from gobby.utils.local_token import daemon_auth_headers

from ._signed_daemon_request import signed_daemon_headers
from .utils_process import format_uptime

PROTECTED_RUN_POLL_INTERVAL_SECONDS = 15.0
# The same bound as the handoff half of --wait: a deferred stop must not fire
# hours later (the dream runs for hours), so the wait gives up and refuses.
PROTECTED_RUN_MAX_WAIT_SECONDS = 600.0
_FETCH_TIMEOUT_SECONDS = 3.0

StepFn = Callable[..., None]
FetchFn = Callable[[int], list[dict[str, Any]]]


class ProtectedRunsUnknown(RuntimeError):
    """The daemon answered, but not with a protected-run list this process can read."""


def fetch_protected_runs(http_port: int) -> list[dict[str, Any]]:
    """Ask the daemon for its active restart-protected cron runs.

    The admin API requires the local CLI token. A daemon that cannot be reached
    holds no lease this process could honor, so transport failures report no
    runs. A daemon that answers without a readable run list (a 401 without the
    token, a 503 while starting) leaves the lease unknown and raises
    ``ProtectedRunsUnknown``. The one readable 503 is gdaemon's gate refusal for a generation
    that never opened while no opened worker may be live: it reports no runs.
    """
    try:
        response = httpx.get(
            f"http://localhost:{http_port}{PROTECTED_RUNS_PATH}",
            headers=daemon_auth_headers(),
            timeout=_FETCH_TIMEOUT_SECONDS,
        )
    except httpx.HTTPError:
        return []
    return _runs_from(response)


def fetch_signed_protected_runs(http_port: int) -> list[dict[str, Any]]:
    """A spawned seat's protected-run check: a signed GET, so its bearer never leaves the process.

    A seat that cannot sign a request or reach its daemon holds no lease it can honor, so it
    reports no runs. An answer without a readable run list raises ``ProtectedRunsUnknown``, as
    for the operator's probe. The daemon's restart route still refuses a protected restart unless
    forced.
    """
    headers = signed_daemon_headers(http_port, method="GET", path=PROTECTED_RUNS_PATH)
    if headers is None:
        return []
    try:
        response = httpx.get(
            f"http://localhost:{http_port}{PROTECTED_RUNS_PATH}",
            headers=headers,
            timeout=_FETCH_TIMEOUT_SECONDS,
        )
    except httpx.HTTPError:
        return []
    return _runs_from(response)


def _runs_from(response: httpx.Response) -> list[dict[str, Any]]:
    admission = _gate_admission(response) if response.status_code == 503 else None
    if admission is not None:
        if _never_opened_with_no_live_worker(admission):
            return []
        raise ProtectedRunsUnknown(
            "the daemon's front door is still gated and its supervisor has not yet seen its "
            "own worker exit, so a worker started by an earlier supervisor, which may be "
            "running a protected cron job, cannot be ruled out"
        )
    if response.status_code != 200:
        raise ProtectedRunsUnknown(
            f"the daemon answered {response.status_code} to the protected-run probe"
        )
    try:
        payload = response.json()
    except ValueError as exc:
        raise ProtectedRunsUnknown("the daemon's protected-run answer was not JSON") from exc
    runs = payload.get("runs") if isinstance(payload, dict) else None
    if not isinstance(runs, list):
        raise ProtectedRunsUnknown("the daemon's protected-run answer held no run list")
    return [run for run in runs if isinstance(run, dict)]


# Gate states whose generation has never opened: cron starts only at Open, and Sealed never
# follows Open within a generation.
_NEVER_OPENED_STATES = frozenset({"unbound", "sealed"})


def _gate_admission(response: httpx.Response) -> dict[str, Any] | None:
    """The admission report of gdaemon's gate refusal, or None for any other answer."""
    try:
        payload = response.json()
    except ValueError:
        return None
    backend = payload.get("backend") if isinstance(payload, dict) else None
    admission = backend.get("admission") if isinstance(backend, dict) else None
    return admission if isinstance(admission, dict) else None


def _never_opened_with_no_live_worker(admission: dict[str, Any]) -> bool:
    """Whether a gate refusal is for a generation that never opened, while no worker an earlier
    generation opened may still be alive.

    Such a refusal holds no protected-run lease. ``opened_worker_live`` must be exactly false:
    a missing flag (an older gdaemon) or any other value leaves the answer unknown.
    """
    return (
        admission.get("state") in _NEVER_OPENED_STATES
        and admission.get("opened_worker_live") is False
    )


def describe_protected_run(run: dict[str, Any]) -> str:
    """Render one protected run as ``name (running 1h 2m, at most 3h 28m left)``."""
    name = str(run.get("job_name") or run.get("run_id") or "cron run")
    elapsed = format_uptime(float(run.get("elapsed_seconds") or 0.0))
    remaining = format_uptime(float(run.get("remaining_seconds") or 0.0))
    return f"{name} (running {elapsed}, at most {remaining} left)"


def clear_protected_runs(
    http_port: int,
    *,
    force: bool,
    wait: bool,
    step: StepFn,
    fetch: FetchFn = fetch_protected_runs,
) -> bool:
    """Return whether shutdown may proceed under the protected-run policy.

    ``force`` proceeds after naming what it interrupts; ``wait`` polls until
    every protected run reaches a terminal state, bounded by the runs' own
    remaining timeouts and by ``PROTECTED_RUN_MAX_WAIT_SECONDS``; otherwise an
    active protected run refuses the stop. An unknown answer follows the same
    rule as ``force``: proceed when forced, refuse otherwise. Every refusal
    happens before any stop.
    """
    try:
        runs = fetch(http_port)
    except ProtectedRunsUnknown as exc:
        return _unknown_answer(step, exc, force=force)
    if not runs:
        return True
    if force:
        for run in runs:
            step(
                f"Interrupting protected cron run {describe_protected_run(run)}; "
                "it resumes after the next start"
            )
        return True
    if not wait:
        for run in runs:
            step(f"Protected cron run active: {describe_protected_run(run)}", error=True)
        step(
            "Refusing to stop the daemon; re-run with --wait to defer until it finishes "
            "or --force to interrupt it now",
            error=True,
        )
        return False

    longest = max(float(run.get("remaining_seconds") or 0.0) for run in runs)
    budget = min(longest + PROTECTED_RUN_POLL_INTERVAL_SECONDS, PROTECTED_RUN_MAX_WAIT_SECONDS)
    deadline = time.monotonic() + budget
    step(
        "Waiting for protected cron run(s) to finish: "
        + ", ".join(describe_protected_run(run) for run in runs)
    )
    while runs:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            for run in runs:
                step(f"Protected cron run still active: {describe_protected_run(run)}", error=True)
            step(
                f"Refusing to stop the daemon after waiting {format_uptime(budget)}; "
                "re-run with --wait later or --force to interrupt it now",
                error=True,
            )
            return False
        time.sleep(min(PROTECTED_RUN_POLL_INTERVAL_SECONDS, remaining))
        try:
            runs = fetch(http_port)
        except ProtectedRunsUnknown as exc:
            return _unknown_answer(step, exc, force=force)
    step("Protected cron run(s) finished")
    return True


def _unknown_answer(step: StepFn, exc: ProtectedRunsUnknown, *, force: bool) -> bool:
    """Apply the stop policy when the daemon's protected-run answer cannot be read."""
    if force:
        step(
            f"The daemon's protected-run answer is unknown ({exc}); proceeding without knowing "
            "whether a cron run is active"
        )
        return True
    step(
        f"The daemon's protected-run answer is unknown ({exc}); refusing to stop the daemon "
        "without knowing whether a cron run is active; re-run with --force to proceed anyway",
        error=True,
    )
    return False


__all__ = [
    "PROTECTED_RUN_MAX_WAIT_SECONDS",
    "PROTECTED_RUN_POLL_INTERVAL_SECONDS",
    "ProtectedRunsUnknown",
    "clear_protected_runs",
    "describe_protected_run",
    "fetch_protected_runs",
]
