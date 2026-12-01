"""
Status message formatting for Gobby daemon.

Provides consistent status display across CLI and MCP server.
"""

import logging
from dataclasses import dataclass, field
from datetime import datetime
from typing import Any

import httpx

from gobby.storage.schema_divergence import SchemaHeads
from gobby.storage.sessions._constants import LIVE_SESSION_STATUS_ORDER
from gobby.utils.dependency_requirements import STARTING_GRACE_SECONDS
from gobby.utils.local_token import daemon_auth_headers
from gobby.utils.postgres_extensions import BASELINE_POSTGRES_EXTENSIONS

logger = logging.getLogger(__name__)

# Label width for alignment in status sections
_LW = 18
_FULL_BM25_CHECK = "gobby postgres status"
# Error text of the placeholder generation row written before its first probe.
# generation_endpoint_health writes it; this renderer reads it, so both import it.
PROBE_PENDING_ERROR = "probe pending"
# The managed native binaries, in install-set order. gterm and gclient were
# absent here while the payload carried them, so a stale gclient reported
# nothing at all: see #22551.
_MANAGED_BIN_LABELS = ("gcode", "ghook", "gterm", "gclient")
_CODING_CLI_LABELS = (
    ("agy", "Antigravity CLI"),
    ("claude", "Claude Code"),
    ("codex", "Codex CLI"),
    ("droid", "Droid CLI"),
    ("grok", "Grok CLI"),
)


@dataclass(frozen=True)
class EndpointProbeFailure:
    """A failed daemon HTTP endpoint probe."""

    endpoint: str
    error_class: str
    detail: str | None = None

    def describe(self) -> str:
        description = f"endpoint {self.endpoint} failed with {self.error_class}"
        if self.detail:
            description += f" ({self.detail})"
        return description


@dataclass(frozen=True)
class RichStatusProbe:
    """Rich status data plus the fallback health-probe outcome."""

    api_data: dict[str, Any] = field(default_factory=dict)
    health_confirmed: bool = False
    status_failure: EndpointProbeFailure | None = None
    health_failure: EndpointProbeFailure | None = None


def _exception_failure(endpoint: str, exc: Exception) -> EndpointProbeFailure:
    detail = str(exc).strip() or None
    return EndpointProbeFailure(
        endpoint=endpoint,
        error_class=type(exc).__name__,
        detail=detail,
    )


def native_runtime_refusal(response: httpx.Response) -> str | None:
    """Describe the native owner's typed standby or startup refusal."""
    if response.status_code != 503:
        return None
    try:
        payload = response.json()
    except (TypeError, ValueError):
        return None
    if not isinstance(payload, dict):
        return None
    backend = payload.get("backend")
    if not isinstance(backend, dict):
        return None
    if backend.get("state") == "standby":
        return "standby (another daemon holds the runtime lease)"
    if backend.get("state") == "refused":
        reason = backend.get("refusal")
        return f"refused ({reason})" if isinstance(reason, str) else "refused"
    return None


def _http_failure(endpoint: str, response: httpx.Response) -> EndpointProbeFailure:
    return EndpointProbeFailure(
        endpoint=endpoint,
        error_class="HTTPStatusError",
        detail=native_runtime_refusal(response) or f"HTTP {response.status_code}",
    )


async def fetch_rich_status(http_port: int, timeout: float = 3.0) -> RichStatusProbe:
    """Fetch rich status, falling back to the lightweight health endpoint."""
    status_endpoint = "/api/admin/status"
    health_endpoint = "/api/health"
    origin = f"http://127.0.0.1:{http_port}"
    headers = daemon_auth_headers()

    async with httpx.AsyncClient() as client:
        try:
            response = await client.get(
                f"{origin}{status_endpoint}",
                headers=headers,
                timeout=timeout,
            )
            if response.status_code == 200:
                payload = response.json()
                if isinstance(payload, dict):
                    return RichStatusProbe(api_data=payload, health_confirmed=True)
                status_failure = EndpointProbeFailure(
                    endpoint=status_endpoint,
                    error_class="ResponseTypeError",
                    detail=f"expected object, received {type(payload).__name__}",
                )
            else:
                status_failure = _http_failure(status_endpoint, response)
        except Exception as exc:
            status_failure = _exception_failure(status_endpoint, exc)

        logger.debug("Daemon rich status probe failed: %s", status_failure.describe())
        try:
            response = await client.get(
                f"{origin}{health_endpoint}",
                headers=headers,
                timeout=timeout,
            )
            if response.status_code == 200:
                return RichStatusProbe(
                    status_failure=status_failure,
                    health_confirmed=True,
                )
            health_failure = _http_failure(health_endpoint, response)
        except Exception as exc:
            health_failure = _exception_failure(health_endpoint, exc)

    logger.debug("Daemon health fallback failed: %s", health_failure.describe())
    return RichStatusProbe(
        status_failure=status_failure,
        health_failure=health_failure,
    )


def _format_bytes(n: int) -> str:
    """Format bytes as human-readable size."""
    if n < 1024:
        return f"{n} B"
    if n < 1024 * 1024:
        return f"{n / 1024:.1f} KB"
    if n < 1024 * 1024 * 1024:
        return f"{n / (1024 * 1024):.1f} MB"
    return f"{n / (1024 * 1024 * 1024):.1f} GB"


def _safe_status_text(value: Any) -> str | None:
    if isinstance(value, str):
        stripped = value.strip()
        return stripped or None
    return None


def _format_postgres_host_db(payload: dict[str, Any]) -> str | None:
    host = _safe_status_text(payload.get("dsn_host"))
    db_name = _safe_status_text(payload.get("dsn_db"))
    if host and db_name:
        return f"{host}/{db_name}"
    return host or db_name


def _format_postgres_extensions(payload: dict[str, Any]) -> str | None:
    extensions = payload.get("extensions")
    if not isinstance(extensions, dict) or not extensions:
        return None

    missing = [
        name
        for name in BASELINE_POSTGRES_EXTENSIONS
        if name in extensions and not extensions.get(name)
    ]
    if missing:
        return f"missing {', '.join(missing)}"
    return "extensions ok"


def _format_postgres_code_index(payload: dict[str, Any]) -> str | None:
    """Say when BM25 segments were last verified; daemon status checks presence only."""
    code_index = payload.get("code_index")
    if not isinstance(code_index, dict):
        return None
    if not code_index.get("healthy"):
        return f"BM25 degraded, run {_FULL_BM25_CHECK}"
    verification = code_index.get("verification")
    verified_at = (
        _safe_status_text(verification.get("verified_at"))
        if isinstance(verification, dict)
        else None
    )
    if verified_at is None:
        return f"BM25 present, unverified since start, full check: {_FULL_BM25_CHECK}"
    try:
        local_time = datetime.fromisoformat(verified_at).astimezone().strftime("%H:%M")
    except ValueError:
        local_time = verified_at
    return f"BM25 verified at startup {local_time}, full check: {_FULL_BM25_CHECK}"


def _format_postgres_service_status(payload: Any) -> str | None:
    """Format a compact PostgreSQL hub service status without exposing DSNs."""
    if not isinstance(payload, dict):
        return None

    if payload.get("status") == "unknown":
        return f"status unknown ({_safe_status_text(payload.get('error')) or 'no detail'})"

    mode = _safe_status_text(payload.get("mode")) or "unknown"
    if payload.get("available") is False:
        details = [mode]
        error = _safe_status_text(payload.get("error"))
        if error:
            details.append(error)
        return f"unavailable ({'; '.join(details)})"

    details = [mode]
    for part in (
        _format_postgres_host_db(payload),
        _format_postgres_extensions(payload),
        _format_postgres_code_index(payload),
    ):
        if part:
            details.append(part)

    health = "healthy" if payload.get("healthy") else "unhealthy"
    return f"{health} ({'; '.join(details)})"


def _provider_model_count(provider_models: Any, provider: str) -> int | None:
    if not isinstance(provider_models, dict):
        return None
    info = provider_models.get(provider)
    if not isinstance(info, dict):
        return None
    count = info.get("model_count")
    if isinstance(count, int) and not isinstance(count, bool) and count > 0:
        return count
    return None


def _format_coding_cli_details(
    hooks: dict[str, Any],
    provider_models: Any,
    name: str,
    drift: dict[str, Any] | None = None,
) -> str:
    parts = []
    if hooks.get(name):
        parts.append("hooks installed")
    stale_events = drift.get(name) if isinstance(drift, dict) else None
    if isinstance(stale_events, list) and stale_events:
        parts.append("stale hook events: " + ", ".join(str(event) for event in stale_events))

    model_count = _provider_model_count(provider_models, name)
    if model_count is not None:
        plural = "s" if model_count != 1 else ""
        parts.append(f"{model_count} model{plural} available")

    return f" ({', '.join(parts)})" if parts else ""


def _dependency_sections(
    deps_info: dict[str, Any] | None,
) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
    dependencies = _mapping_section(deps_info, "dependencies")
    return (
        _mapping_section(dependencies, "required"),
        _mapping_section(dependencies, "optional"),
        _mapping_section(deps_info, "runtime"),
    )


def _mapping_section(value: dict[str, Any] | None, key: str) -> dict[str, Any]:
    if not isinstance(value, dict):
        return {}
    section = value.get(key)
    return section if isinstance(section, dict) else {}


def _unhealthy_required_dependencies(deps_info: dict[str, Any] | None) -> list[tuple[str, str]]:
    required, _, runtime = _dependency_sections(deps_info)
    unhealthy: list[tuple[str, str]] = []
    for name, record in {**runtime, **required}.items():
        # A probe that missed the status deadline is unknown, not unhealthy.
        if not isinstance(record, dict) or record.get("state") in {"healthy", "timed_out"}:
            continue
        error = _safe_status_text(record.get("error")) or "dependency is unhealthy"
        unhealthy.append((str(name), error))
    return unhealthy


def _format_dependency_record(record: Any, *, managed: bool = False) -> str:
    if not isinstance(record, dict):
        return "invalid"
    state = _safe_status_text(record.get("state")) or "invalid"
    installed = _safe_status_text(record.get("installed_version"))
    minimum = _safe_status_text(record.get("minimum_version"))
    expected = _safe_status_text(record.get("expected_version"))
    if state == "healthy":
        value = installed or "verified"
        if managed:
            return f"{value} (managed, verified)"
        if minimum:
            return f"{value} (min: {minimum})"
        if expected:
            return f"{value} (expected: {expected})"
        return value
    details: list[str] = []
    if installed:
        details.append(f"detected: {installed}")
    if minimum:
        details.append(f"min: {minimum}")
    if expected:
        details.append(f"expected: {expected}")
    return f"{state} ({'; '.join(details)})" if details else state


def format_status_message(
    *,
    running: bool,
    pid: int | None = None,
    uptime: str | None = None,
    http_port: int | None = None,
    websocket_port: int | None = None,
    service_info: str | None = None,
    # Raw API data (new approach — pass full sections)
    api_data: dict[str, Any] | None = None,
    # UI info
    ui_enabled: bool | None = None,
    ui_mode: str | None = None,
    ui_url: str | None = None,
    ui_pid: int | None = None,
    # Paths
    log_files: str | None = None,
    # Deps info (from collect_all_deps)
    deps_info: dict[str, Any] | None = None,
    # Config mismatches
    config_issues: list[dict[str, str]] | None = None,
    schema_heads: SchemaHeads | None = None,
    control_plane_error: str | None = None,
    status_details_error: str | None = None,
    process_uptime_seconds: float | None = None,
    unsupported_platform: bool = False,
    **kwargs: Any,
) -> str:
    """Format the full operational health dashboard for gobby status."""
    lines: list[str] = []
    data = api_data or {}
    unhealthy_dependencies = _unhealthy_required_dependencies(deps_info)
    raw_timed_out = (deps_info or {}).get("timed_out")
    timed_out = [str(name) for name in raw_timed_out] if isinstance(raw_timed_out, list) else []
    starting = (
        running
        and control_plane_error is not None
        and not unhealthy_dependencies
        and process_uptime_seconds is not None
        and process_uptime_seconds < STARTING_GRACE_SECONDS
    )

    lines.append("=" * 70)
    lines.append("GOBBY DAEMON STATUS")
    lines.append("=" * 70)
    lines.append("")

    # ---- Runtime ----
    lines.append("Runtime:")
    if unsupported_platform:
        lines.append(f"  {'Status:':<{_LW}}Unsupported (native Windows; use WSL 2)")
    elif running:
        if starting:
            status_str = f"Starting (PID: {pid})" if pid else "Starting"
        elif control_plane_error or unhealthy_dependencies:
            if control_plane_error:
                status_str = f"Degraded (PID: {pid}; HTTP unavailable)" if pid else "Degraded"
            else:
                status_str = f"Degraded (PID: {pid})" if pid else "Degraded"
        else:
            status_str = f"Running (PID: {pid})" if pid else "Running"
        lines.append(f"  {'Status:':<{_LW}}{status_str}")

        if service_info:
            lines.append(f"  {'Install:':<{_LW}}{service_info}")

        if uptime:
            lines.append(f"  {'Uptime:':<{_LW}}{uptime}")

        process = data.get("process")
        if process:
            mem = process.get("memory_rss_mb")
            cpu = process.get("cpu_percent")
            parts = []
            if mem is not None:
                parts.append(f"{mem:.1f} MB")
            if cpu is not None:
                parts.append(f"CPU: {cpu:.1f}%")
            if parts:
                lines.append(f"  {'Memory:':<{_LW}}{' | '.join(parts)}")

        fd = data.get("fd_usage", {})
        if fd.get("current") is not None:
            lines.append(
                f"  {'File descriptors:':<{_LW}}{fd['current']} / {fd.get('soft_limit', '?')}"
            )

        db_size = data.get("db_size_bytes")
        if db_size is not None:
            lines.append(f"  {'Database:':<{_LW}}{_format_bytes(db_size)}")

        last_shutdown = data.get("last_shutdown")
        if last_shutdown:
            lines.append(f"  {'Last shutdown:':<{_LW}}{last_shutdown}")
    else:
        lines.append(f"  {'Status:':<{_LW}}Stopped")

    _, _, runtime_dependencies = _dependency_sections(deps_info)
    python_status = runtime_dependencies.get("python")
    if python_status:
        lines.append(f"  {'Python:':<{_LW}}{_format_dependency_record(python_status)}")

    lines.append("")

    # ---- Network ----
    if running and (http_port or websocket_port):
        lines.append("Network:")
        if http_port:
            lines.append(f"  {'HTTP:':<{_LW}}localhost:{http_port}")
        if websocket_port:
            lines.append(f"  {'WebSocket:':<{_LW}}localhost:{websocket_port}")

        # Tailscale
        ts_info = _mapping_section(deps_info, "integrations").get("tailscale")
        if ts_info and isinstance(ts_info, dict) and ts_info.get("hostname"):
            ts_line = f"https://{ts_info['hostname']}"
            if ts_info.get("serving"):
                ts_line += f" (serving, funnel: {'on' if ts_info.get('funnel') else 'off'})"
            lines.append(f"  {'Tailscale:':<{_LW}}{ts_line}")

        # Web UI
        if ui_enabled and ui_url:
            ui_detail = ui_url
            if ui_mode:
                ui_detail += f" ({ui_mode}"
                if ui_pid:
                    ui_detail += f", PID: {ui_pid}"
                ui_detail += ")"
            lines.append(f"  {'Web UI:':<{_LW}}{ui_detail}")

        lines.append("")

    # ---- Gobby CLIs ----
    if deps_info and deps_info.get("gobby"):
        gobby = deps_info["gobby"]
        lines.append("Gobby:")
        if gobby.get("gobby"):
            lines.append(f"  {'gobby:':<{_LW}}{gobby['gobby']}")
        for name in _MANAGED_BIN_LABELS:
            version = gobby.get(name)
            if version:
                path = gobby.get(f"{name}_path")
                detail = f"{version}{f' ({path})' if path else ''}"
                # gclient and gterm carry a static crate version that does not
                # move between builds, so the version alone cannot say whether
                # the operator is running what they last edited.
                if gobby.get(f"{name}_stale"):
                    detail += "  [stale: rebuild and install]"
                lines.append(f"  {f'{name}:':<{_LW}}{detail}")
            elif version is None:
                missing = "timed out" if f"gobby.{name}" in timed_out else "not installed"
                lines.append(f"  {f'{name}:':<{_LW}}{missing}")

        lines.append("")

    # ---- Coding CLIs ----
    if deps_info and deps_info.get("coding_clis"):
        clis = deps_info["coding_clis"]
        hooks = clis.get("hooks", {})
        hook_drift = clis.get("hook_drift", {})
        provider_models = data.get("provider_models")
        lines.append("Coding CLIs:")
        for name, label in _CODING_CLI_LABELS:
            version = clis.get(name)
            details = _format_coding_cli_details(hooks, provider_models, name, hook_drift)
            if version:
                lines.append(f"  {label + ':':<{_LW}}{version}{details}")
            else:
                missing = "timed out" if f"coding_clis.{name}" in timed_out else "not installed"
                lines.append(f"  {label + ':':<{_LW}}{missing}{details}")
        lines.append("")

    # ---- Git hooks ----
    git_hook_drift = _mapping_section(deps_info, "git_hook_drift")
    if git_hook_drift:
        lines.append("Git hooks:")
        for root_path, stale_hooks in sorted(git_hook_drift.items()):
            hook_names = ", ".join(str(hook) for hook in stale_hooks)
            lines.append(f"  {root_path}")
            lines.append(
                f"    stale sections: {hook_names} (run 'gobby install git-hooks' in that checkout)"
            )
        lines.append("")

    # ---- Services ----
    if running:
        lines.append("Services:")
        services = _mapping_section(deps_info, "services")
        integrations = _mapping_section(deps_info, "integrations")

        # Docker Engine and Compose
        docker = services.get("docker") if isinstance(services, dict) else None
        if docker:
            docker_detail = _format_dependency_record(docker)
            if isinstance(docker, dict) and docker.get("state") == "healthy":
                docker_state = "running" if services.get("docker_running") else "stopped"
                docker_detail = f"{docker_detail} ({docker_state})"
            lines.append(f"  {'Docker Engine:':<{_LW}}{docker_detail}")
        compose = services.get("docker_compose") if isinstance(services, dict) else None
        if compose:
            lines.append(f"  {'Docker Compose:':<{_LW}}{_format_dependency_record(compose)}")

        # PostgreSQL hub
        postgres_status = _format_postgres_service_status(data.get("postgres"))
        if postgres_status:
            lines.append(f"  {'PostgreSQL:':<{_LW}}{postgres_status}")

        # Qdrant
        memory = data.get("memory", {})
        qdrant = memory.get("qdrant", {})
        if qdrant.get("configured"):
            status_str = "healthy" if qdrant.get("healthy") else "unhealthy"
            lines.append(f"  {'Qdrant:':<{_LW}}{status_str}")

        # FalkorDB
        falkordb = memory.get("falkordb", {})
        if falkordb.get("configured") or falkordb.get("installed"):
            url_str = f" ({falkordb['url']})" if falkordb.get("url") else ""
            if falkordb.get("healthy"):
                lines.append(f"  {'FalkorDB:':<{_LW}}healthy{url_str}")
            elif falkordb.get("configured") and falkordb.get("installed"):
                lines.append(f"  {'FalkorDB:':<{_LW}}not responding{url_str}")
            elif falkordb.get("installed"):
                lines.append(f"  {'FalkorDB:':<{_LW}}installed, not configured{url_str}")
            else:
                lines.append(f"  {'FalkorDB:':<{_LW}}not installed")

        # Embeddings
        configured_embeddings_provider = integrations.get("embeddings_provider")
        ollama = integrations.get("ollama")
        lmstudio = integrations.get("lmstudio")
        if (
            isinstance(configured_embeddings_provider, dict)
            and configured_embeddings_provider.get("status") == "degraded"
        ):
            error = _safe_status_text(configured_embeddings_provider.get("error"))
            detail = f" ({error})" if error else ""
            lines.append(f"  {'Embeddings:':<{_LW}}degraded{detail}")
        elif configured_embeddings_provider == "ollama":
            if isinstance(ollama, dict) and ollama.get("running"):
                ver_str = f" (v{ollama['version']})" if ollama.get("version") else ""
                lines.append(f"  {'Embeddings:':<{_LW}}Ollama{ver_str}")
            elif isinstance(ollama, dict):
                lines.append(f"  {'Embeddings:':<{_LW}}Ollama (stopped)")
            else:
                lines.append(f"  {'Embeddings:':<{_LW}}Ollama")
        elif configured_embeddings_provider == "lmstudio":
            if isinstance(lmstudio, dict) and lmstudio.get("running"):
                lines.append(f"  {'Embeddings:':<{_LW}}LM Studio (running)")
            elif isinstance(lmstudio, dict):
                lines.append(f"  {'Embeddings:':<{_LW}}LM Studio (stopped)")
            else:
                lines.append(f"  {'Embeddings:':<{_LW}}LM Studio")
        elif configured_embeddings_provider == "openai":
            lines.append(f"  {'Embeddings:':<{_LW}}OpenAI")
        elif configured_embeddings_provider == "vllm":
            lines.append(f"  {'Embeddings:':<{_LW}}vLLM")
        elif configured_embeddings_provider == "openai-compatible":
            lines.append(f"  {'Embeddings:':<{_LW}}OpenAI-compatible endpoint")
        elif configured_embeddings_provider == "none":
            lines.append(f"  {'Embeddings:':<{_LW}}disabled")
        elif isinstance(ollama, dict) and ollama.get("running"):
            ver_str = f" (v{ollama['version']})" if ollama.get("version") else ""
            lines.append(f"  {'Embeddings:':<{_LW}}Ollama{ver_str}")
        elif isinstance(lmstudio, dict) and lmstudio.get("running"):
            lines.append(f"  {'Embeddings:':<{_LW}}LM Studio (running)")
        elif isinstance(ollama, dict):
            lines.append(f"  {'Embeddings:':<{_LW}}Ollama (stopped)")
        elif isinstance(lmstudio, dict):
            lines.append(f"  {'Embeddings:':<{_LW}}LM Studio (stopped)")

        generation_endpoints = data.get("generation_endpoints")
        if isinstance(generation_endpoints, list):
            printed = 0
            for entry in generation_endpoints:
                if not isinstance(entry, dict):
                    continue
                name = _safe_status_text(entry.get("name")) or "endpoint"
                provider_label = _safe_status_text(entry.get("provider_label"))
                api_base = _safe_status_text(entry.get("api_base")) or ""
                origin = api_base.rstrip("/")
                if origin.endswith("/v1"):
                    origin = origin[: -len("/v1")]
                if entry.get("healthy"):
                    served = (
                        _safe_status_text(entry.get("served_model"))
                        or _safe_status_text(entry.get("model"))
                        or "unknown model"
                    )
                    state = f"healthy, {served}"
                else:
                    error = _safe_status_text(entry.get("error")) or "unknown error"
                    if len(error) > 80:
                        error = f"{error[:77]}..."
                    if error == PROBE_PENDING_ERROR:
                        state = f"pending ({error})"
                    else:
                        state = f"unreachable ({error})"
                identity = f"{name} ({provider_label})" if provider_label else name
                detail = f"{identity} {origin} — {state}" if origin else f"{identity} — {state}"
                row_label = "Generation:" if printed == 0 else ""
                lines.append(f"  {row_label:<{_LW}}{detail}")
                printed += 1

        automation_loop = (
            data.get("system_services", {}).get("automation_loop")
            if isinstance(data.get("system_services"), dict)
            else None
        )
        if isinstance(automation_loop, dict):
            enabled = automation_loop.get("enabled")
            running_loop = automation_loop.get("running")
            interval = automation_loop.get("interval_seconds")
            status_str = "running" if running_loop else "stopped"
            if enabled is False:
                status_str = "disabled"
            detail = f"{status_str}"
            if interval is not None:
                detail += f" (every {interval}s)"
            lines.append(f"  {'Automation:':<{_LW}}{detail}")

        lines.append("")

    if schema_heads is not None:
        lines.append("Schema:")
        lines.append(f"  {'Heads:':<{_LW}}{schema_heads.describe()}")
        lines.append("")

    # ---- Dependencies ----
    required_dependencies, optional_dependencies, _ = _dependency_sections(deps_info)
    labels = {
        "git": "git",
        "node": "node",
        "srt": "SRT",
        "impeccable": "Impeccable",
    }
    managed_dependencies = {"srt", "impeccable"}
    if required_dependencies:
        lines.append("Required Dependencies:")
        for name, record in required_dependencies.items():
            if name == "docker_compose":
                continue
            label = labels.get(name, name)
            lines.append(
                f"  {label + ':':<{_LW}}"
                f"{_format_dependency_record(record, managed=name in managed_dependencies)}"
            )
        lines.append("")

    if optional_dependencies:
        lines.append("Optional Dependencies:")
        for name, record in optional_dependencies.items():
            label = labels.get(name, name)
            lines.append(
                f"  {label + ':':<{_LW}}"
                f"{_format_dependency_record(record, managed=name in managed_dependencies)}"
            )
        lines.append("")

    # ---- Active Work (only if non-zero) ----
    if running:
        sessions = data.get("sessions", {})
        agents = data.get("agents", {})
        pipelines = data.get("pipelines", {})

        active_parts: list[tuple[str, str]] = []
        session_parts = [
            f"{sessions.get(status, 0)} {status.replace('_', ' ')}"
            for status in LIVE_SESSION_STATUS_ORDER
            if sessions.get(status, 0)
        ]
        if session_parts:
            active_parts.append(("Sessions", ", ".join(session_parts)))

        a_running = agents.get("running", 0)
        if a_running:
            active_parts.append(("Agents", f"{a_running} running"))

        p_running = pipelines.get("running", 0)
        p_waiting = pipelines.get("waiting_approval", 0)
        if p_running or p_waiting:
            parts = []
            if p_running:
                parts.append(f"{p_running} running")
            if p_waiting:
                parts.append(f"{p_waiting} waiting approval")
            active_parts.append(("Pipelines", ", ".join(parts)))

        if active_parts:
            lines.append("Active Work:")
            for label, detail in active_parts:
                lines.append(f"  {label + ':':<{_LW}}{detail}")
            lines.append("")

    # ---- Health Issues (only if problems exist) ----
    health_issues: list[str] = []

    if control_plane_error and not starting:
        health_issues.append(f"Daemon control plane: {control_plane_error}")

    if status_details_error:
        health_issues.append(f"Status details: {status_details_error}")

    for name, error in unhealthy_dependencies:
        health_issues.append(f"Required dependency {name}: {error}")

    if timed_out:
        health_issues.append(f"Status probes timed out: {', '.join(timed_out)}")

    degraded_services = data.get("degraded_services")
    if isinstance(degraded_services, list):
        for service_name in degraded_services:
            service = _safe_status_text(service_name)
            if service:
                health_issues.append(f"Degraded service: {service}")

    hook_runtime = data.get("hook_runtime")
    if isinstance(hook_runtime, dict):
        runtime_state = _safe_status_text(hook_runtime.get("state"))
        if runtime_state not in {None, "absent", "compatible"}:
            runtime_detail = _safe_status_text(hook_runtime.get("detail"))
            hook_issue = f"Hook runtime: {runtime_state}"
            if runtime_detail:
                hook_issue += f" — {runtime_detail}"
            health_issues.append(hook_issue)

    # Config mismatches
    if config_issues:
        for issue in config_issues:
            health_issues.append(f"{issue['subsystem']}: {issue['error']}")

    # MCP unhealthy
    mcp_servers = data.get("mcp_servers", {})
    for name, info in mcp_servers.items():
        if info.get("internal"):
            continue
        health = info.get("health")
        last_error = _safe_status_text(info.get("last_error"))
        error_suffix = f": {last_error}" if last_error else ""
        if health and health not in ("healthy", "unknown"):
            health_issues.append(f"MCP: {name} — {health}{error_suffix}")
        elif info.get("consecutive_failures", 0) > 0:
            health_issues.append(
                f"MCP: {name} — {info['consecutive_failures']} consecutive failures{error_suffix}"
            )

    provider_models = data.get("provider_models", {})
    for name, info in provider_models.items():
        source = info.get("source")
        error = info.get("error")
        if source == "cache":
            health_issues.append(
                f"Provider models: {name} — using cache ({error or 'probe failed'})"
            )
        elif source == "failed":
            health_issues.append(f"Provider models: {name} — {error or 'discovery failed'}")

    postgres = data.get("postgres")
    if isinstance(postgres, dict):
        code_index = postgres.get("code_index")
        if postgres.get("status") == "unknown":
            health_issues.append(f"PostgreSQL: {_format_postgres_service_status(postgres)}")
        elif postgres.get("available") is False:
            error = _safe_status_text(postgres.get("error")) or "status unavailable"
            health_issues.append(f"PostgreSQL: {error}")
        elif postgres.get("healthy") is False:
            health_issues.append("PostgreSQL: unhealthy")
        elif isinstance(code_index, dict) and not code_index.get("healthy"):
            health_issues.append(f"PostgreSQL: code index degraded, run {_FULL_BM25_CHECK}")

    if health_issues:
        lines.append("Health Issues:")
        for issue_msg in health_issues:
            lines.append(f"  ! {issue_msg}")
        lines.append("")

    # ---- Footer ----
    lines.append("=" * 70)

    return "\n".join(lines)


def format_startup_summary(
    *,
    pid: int,
    http_port: int,
    websocket_port: int,
    ui_url: str | None = None,
    ui_mode: str | None = None,
    log_files: str | None = None,
) -> str:
    """Compact summary shown after daemon startup."""
    lines = [f"Gobby daemon ready (PID: {pid})"]
    lines.append(f"  HTTP:      localhost:{http_port}")
    lines.append(f"  WebSocket: localhost:{websocket_port}")
    if ui_url:
        mode_str = f" ({ui_mode})" if ui_mode else ""
        lines.append(f"  Web UI:    {ui_url}{mode_str}")
    if log_files:
        lines.append(f"  Logs:      {log_files}")
    return "\n".join(lines)
