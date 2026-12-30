"""Hub byte budgets for node run reports."""

from __future__ import annotations

from pydantic import BaseModel, ConfigDict, Field


class NodeReportsConfig(BaseModel):
    """Hub report budgets and native remote reconciliation timing."""

    model_config = ConfigDict(extra="forbid")

    max_request_bytes: int = Field(
        default=8 * 1024 * 1024,
        ge=1,
        description=(
            "Largest node request body the hub reads, for run reports and checkout "
            "registrations; larger bodies get 413."
        ),
    )
    max_pending_bytes_per_machine: int = Field(
        default=16 * 1024 * 1024,
        ge=1,
        description=(
            "Report data the hub holds for one machine until it is taken; a report that "
            "would exceed it gets 429 and is retried."
        ),
    )
    reconcile_initial_delay_seconds: int = Field(
        default=5,
        ge=0,
        strict=True,
        description="Seconds before the hub's first native remote reconciliation pass.",
    )
    reconcile_interval_seconds: int = Field(
        default=30,
        ge=1,
        le=18_446_744_073_709_551,
        strict=True,
        description="Seconds between native remote reconciliation passes on the hub.",
    )
    reconcile_stop_timeout_seconds: int = Field(
        default=5,
        ge=1,
        le=18_446_744_073_709_551,
        strict=True,
        description="Seconds the hub waits for an exact stop reply during native reconciliation.",
    )
