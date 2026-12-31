"""Runtime limits for the native hub backup."""

from pydantic import BaseModel, Field


class HubBackupConfig(BaseModel):
    """Timing settings captured before any managed service stops."""

    volume_stop_grace_seconds: int = Field(
        default=45,
        ge=1,
        le=2**32 - 1,
        strict=True,
        description="Seconds Docker allows a managed service to stop before cold volume capture.",
    )
    volume_restart_health_seconds: int = Field(
        default=120,
        ge=1,
        le=2**32 - 1,
        strict=True,
        description="Seconds a managed service may take to become healthy after backup restart.",
    )
