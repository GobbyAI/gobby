"""The read-only ``gobby health`` command."""

from __future__ import annotations

import logging
import sys
import time

import click
import httpx
import psutil

from gobby.cli.daemon_singleton import format_singleton_status
from gobby.runner_pid_file import ProbeState, probe_daemon_lock
from gobby.storage.hub.managed import managed_grant_path
from gobby.storage.schema_divergence import collect_schema_heads
from gobby.utils.daemon_client import DaemonAuthenticationError, DaemonClient
from gobby.utils.daemon_url import resolve_daemon_url

from .installers.service import get_service_status
from .utils import _is_process_alive, format_uptime, get_gobby_home

logger = logging.getLogger(__name__)


def _health_payload(response: httpx.Response) -> object:
    try:
        return response.json()
    except (TypeError, ValueError):
        return None


def admission_status_line(payload: object) -> str | None:
    native = payload.get("gdaemon") if isinstance(payload, dict) else None
    admission = native.get("admission") if isinstance(native, dict) else None
    if not isinstance(admission, dict):
        return None
    state = admission.get("state")
    generation = admission.get("generation")
    incomplete = admission.get("incomplete_generations")
    if (
        not isinstance(state, str)
        or not isinstance(generation, int)
        or not isinstance(incomplete, int)
    ):
        return None
    line = f"  Worker admission {state} (generation {generation}, {incomplete} incomplete)"
    failing_slot = admission.get("failing_slot")
    if isinstance(failing_slot, str):
        line += f", failing slot {failing_slot}"
    return line


async def fetch_admission_status(http_port: int) -> str | None:
    try:
        async with httpx.AsyncClient() as client:
            response = await client.get(f"http://127.0.0.1:{http_port}/api/health", timeout=2.0)
    except httpx.RequestError:
        return None
    return admission_status_line(_health_payload(response))


def report_managed_health(ctx: click.Context) -> None:
    """Report daemon API health without opening the managed seat's restricted hub."""
    from gobby.cli.runtime import get_cli_runtime

    url = resolve_daemon_url(bootstrap_path=get_cli_runtime(ctx).config_file)
    try:
        response = DaemonClient(url=url, timeout=2.0).call_http_api("/api/health", method="GET")
    except DaemonAuthenticationError:
        click.echo("Gobby daemon: authentication failed")
        ctx.exit(1)
    except httpx.RequestError:
        click.echo("Gobby daemon: not responding")
        ctx.exit(1)

    payload = _health_payload(response)
    if admission_line := admission_status_line(payload):
        click.echo(admission_line)
    if response.status_code != 200:
        from gobby.utils.status import native_runtime_refusal

        refusal = native_runtime_refusal(response)
        click.echo(f"Gobby daemon: {refusal or f'unhealthy (HTTP {response.status_code})'}")
        ctx.exit(1)
    if not isinstance(payload, dict) or payload.get("status") not in ("ok", "degraded"):
        click.echo("Gobby daemon: invalid health response")
        ctx.exit(1)
    if payload["status"] == "degraded":
        click.echo("Gobby daemon: degraded")
        _echo_degraded_services(payload)
        hook_runtime = payload.get("hook_runtime")
        if isinstance(hook_runtime, dict):
            for key in ("state", "detail"):
                if isinstance(hook_runtime.get(key), str):
                    click.echo(f"  Hook runtime {key}: {hook_runtime[key]}")
        ctx.exit(1)
    click.echo("Gobby daemon: healthy (daemon API)")
    ctx.exit(0)


def _echo_degraded_services(payload: dict[str, object]) -> None:
    services = payload.get("degraded_services")
    if isinstance(services, list) and all(isinstance(service, str) for service in services):
        if services:
            click.echo(f"  Degraded services: {', '.join(services)}")


@click.command()
@click.pass_context
def health(ctx: click.Context) -> None:
    """Quick one-line daemon health check."""
    from gobby.cli.runtime import get_cli_runtime, require_cli_database

    if managed_grant_path() is not None:
        report_managed_health(ctx)

    pid_file = get_gobby_home() / "gobby.pid"
    probe = probe_daemon_lock(pid_file)
    if probe.state is not ProbeState.DAEMON:
        click.echo(format_singleton_status(probe))
        sys.exit(1)

    config = get_cli_runtime(ctx).read_only_operational_config()
    http_port = config.daemon_port
    pid = probe.pid

    try:
        schema_heads = collect_schema_heads(require_cli_database(ctx, apply_migrations=False))
    except Exception:
        logger.debug("Failed to collect schema heads", exc_info=True)
        schema_heads = collect_schema_heads(None)
    if schema_heads.diverged:
        click.echo(f"Schema: {schema_heads.describe()}")

    if pid is None:
        svc = get_service_status()
        if svc.get("running") and svc.get("pid"):
            pid = svc["pid"]

    if pid is None or not _is_process_alive(pid):
        click.echo("Gobby daemon: not running")
        sys.exit(1)

    try:
        response = httpx.get(f"http://localhost:{http_port}/api/health", timeout=2.0)
        health_payload = _health_payload(response)
        if admission_line := admission_status_line(health_payload):
            click.echo(admission_line)
        if response.status_code == 200:
            if isinstance(health_payload, dict) and health_payload.get("status") == "degraded":
                hook_runtime = health_payload.get("hook_runtime")
                runtime_state = (
                    hook_runtime.get("state") if isinstance(hook_runtime, dict) else "unknown"
                )
                click.echo(f"Gobby daemon: degraded (PID: {pid}, hook runtime: {runtime_state})")
                if isinstance(hook_runtime, dict) and isinstance(hook_runtime.get("detail"), str):
                    click.echo(f"  {hook_runtime['detail']}")
                _echo_degraded_services(health_payload)
                sys.exit(1)
            try:
                proc = psutil.Process(pid)
                uptime_str = format_uptime(time.time() - proc.create_time())
                mem_mb = proc.memory_info().rss / (1024 * 1024)
                click.echo(
                    f"Gobby daemon: healthy (PID: {pid}, uptime: {uptime_str}, mem: {mem_mb:.0f}MB)"
                )
            except Exception:
                click.echo(f"Gobby daemon: healthy (PID: {pid})")
            sys.exit(0)
        click.echo(f"Gobby daemon: unhealthy (HTTP {response.status_code})")
        sys.exit(1)
    except (httpx.RequestError, httpx.TimeoutException):
        click.echo(f"Gobby daemon: not responding (PID: {pid})")
        sys.exit(1)
