"""Host-specific settings for the gterm supervisor."""

from __future__ import annotations

from pydantic import BaseModel, Field

_MIB = 1024 * 1024
DEFAULT_WAKE_DISPATCH_TIMEOUT_MS = 4_000
MIN_WAKE_DISPATCH_TIMEOUT_MS = 100
MAX_WAKE_DISPATCH_TIMEOUT_MS = 4_500


class TerminalHostConfig(BaseModel):
    """Daemon supervision settings for the gterm host process."""

    enabled: bool = Field(
        default=True,
        description="Enable gterm host supervision for native terminals.",
    )
    socket_dir: str = Field(
        default="~/.gobby",
        description="Directory for gterm sockets, pidfile, and control token.",
    )
    binary_path: str | None = Field(
        default=None,
        description="Optional absolute gterm binary path. None uses resolve_native_bin.",
    )
    health_interval_seconds: float = Field(
        default=5.0,
        gt=0,
        description="Seconds between control ping health checks.",
    )
    composer_ledger_save_interval_seconds: float = Field(
        default=1.0,
        ge=0.1,
        le=30,
        description="Seconds between native composer ledger save attempts.",
    )
    restart_max_attempts: int = Field(
        default=5,
        ge=1,
        description="Consecutive host restart failures before native launch is disabled.",
    )
    restart_backoff_ceiling_seconds: float = Field(
        default=30.0,
        gt=0,
        description="Maximum delay between host restart attempts.",
    )
    shutdown_grace_seconds: float = Field(
        default=10.0,
        ge=0,
        description="Grace period for host_shutdown and process-group reaping.",
    )
    commit_deadline_ms: int = Field(
        default=30_000,
        ge=1_000,
        description="Maximum wait for a prepared child to cross the exec-status barrier.",
    )
    frame_attach_ack_timeout_seconds: float = Field(
        default=5.0,
        gt=0,
        description="Maximum wait for the host to acknowledge a frame attachment.",
    )
    write_ack_timeout_seconds: float = Field(
        default=6.0,
        gt=0,
        le=30,
        description=(
            "Control write admission and acknowledgement budgets in seconds. "
            "The acknowledgement budget also includes the batch's longest scheduled delay."
        ),
    )
    wake_dispatch_timeout_ms: int = Field(
        default=DEFAULT_WAKE_DISPATCH_TIMEOUT_MS,
        ge=MIN_WAKE_DISPATCH_TIMEOUT_MS,
        le=MAX_WAKE_DISPATCH_TIMEOUT_MS,
        strict=True,
        description=(
            "Maximum milliseconds the mailbox waits for wake dispatch, including preparation. "
            "A write already in flight keeps ownership until acknowledgement settles."
        ),
    )
    max_attachments_per_terminal: int = Field(
        default=32,
        ge=1,
        description="Maximum user frame attachments on one terminal.",
    )
    max_attachments_total: int | None = Field(
        default=None,
        ge=4,
        description="Optional attachment ceiling including four reserved lifecycle slots.",
    )
    native_scrollback_max_lines: int = Field(
        default=10_000,
        ge=500,
        le=50_000,
        description="Oldest-first native scrollback line ceiling.",
    )
    native_scrollback_max_bytes: int = Field(
        default=8 * _MIB,
        ge=256 * 1024,
        le=32 * _MIB,
        description="Oldest-first native scrollback byte ceiling.",
    )
    launchd_job: bool = Field(
        default=False,
        description="On macOS, start the gterm host as its own per-user launchd job.",
    )
