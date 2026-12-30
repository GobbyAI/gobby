"""Communications configuration models."""

from pydantic import BaseModel, Field, field_validator

from gobby.config.url_validation import validate_endpoint_url


class ChannelDefaults(BaseModel):
    """Default settings for communication channels."""

    rate_limit_per_minute: int = Field(default=30, ge=1)
    burst: int = Field(default=5, ge=1)
    retry_count: int = 3
    poll_interval_seconds: int = 30
    retention_days: int = 90


class CommunicationsConfig(BaseModel):
    """Configuration for the communications framework."""

    enabled: bool = False
    webhook_base_url: str = ""
    channel_defaults: ChannelDefaults = Field(default_factory=ChannelDefaults)
    auto_create_sessions: bool = True
    operator_alert_channel: str = ""
    retention_days: int = Field(
        default=30,
        ge=1,
        le=3650,
        description="Days the native retention pass keeps communications messages and attachments",
    )
    retention_batch_limit: int = Field(
        default=500,
        ge=1,
        le=500,
        description="Maximum messages and maximum orphan attachments removed per native retention pass",
    )
    attachment_max_bytes: int = Field(
        default=65536,
        ge=1,
        description="Largest content, in UTF-8 bytes, that POST /api/comms/attachment sends",
    )
    webhook_max_body_bytes: int = Field(
        default=1048576,
        ge=1,
        description="Largest webhook body, in bytes, that the native webhook route reads",
    )
    webhook_read_timeout_seconds: int = Field(
        default=10,
        ge=1,
        description="Seconds a webhook body may take to reach the native webhook route",
    )
    webhook_max_verifications: int = Field(
        default=16,
        ge=1,
        description="Webhook signature checks the native webhook route runs at once",
    )
    chat_stop_timeout_seconds: int = Field(
        default=30,
        ge=1,
        description="Seconds a native chat command waits for a stopped turn to end",
    )

    @field_validator("webhook_base_url")
    @classmethod
    def validate_webhook_base_url(cls, value: str) -> str:
        if not value:
            return value
        return validate_endpoint_url(value, field_name="webhook_base_url")
