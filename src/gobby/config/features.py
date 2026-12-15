"""
Feature configuration module.

Contains MCP proxy and tool feature Pydantic config models:
- ToolSummarizerConfig: Tool description summarization settings
- RecommendToolsConfig: Tool recommendation settings
- ImportMCPServerConfig: MCP server import settings
- MetricsConfig: Metrics endpoint settings
- ProjectVerificationConfig: Project verification command settings
- ProjectVerificationSynthesisConfig: Project verification AI synthesis settings

Extracted from app.py using Strangler Fig pattern for code decomposition.
"""

from pydantic import BaseModel, ConfigDict, Field, field_validator, model_validator

from gobby.config.feature_base import FeatureDefaultConfig, FeatureProfile

__all__ = [
    "ChatConfig",
    "KnowledgeGraphQueueConfig",
    "ToolSummarizerConfig",
    "RecommendToolsConfig",
    "ImportMCPServerConfig",
    "MergeResolutionConfig",
    "MetricsConfig",
    "ProjectSandboxConfig",
    "ProjectVerificationConfig",
    "ProjectVerificationSynthesisConfig",
    "HookStageConfig",
    "HooksConfig",
    "SkillDescriptionConfig",
    "ToolResultOffloadConfig",
]


class ToolSummarizerConfig(FeatureDefaultConfig):
    """Tool description summarization configuration."""

    enabled: bool = Field(
        default=True,
        description="Enable LLM-based tool description summarization",
    )

    prompt_path: str | None = Field(
        default=None,
        description="Path to custom tool summary prompt template (e.g., 'features/tool_summary')",
    )

    system_prompt_path: str | None = Field(
        default=None,
        description="Path to custom tool summary system prompt (e.g., 'features/tool_summary_system')",
    )

    server_description_prompt_path: str | None = Field(
        default=None,
        description="Path to custom server description prompt (e.g., 'features/server_description')",
    )

    server_description_system_prompt_path: str | None = Field(
        default=None,
        description="Path to custom server description system prompt (e.g., 'features/server_description_system')",
    )


class MergeResolutionConfig(FeatureDefaultConfig):
    """Configuration for merge conflict resolution LLM calls."""

    profile: FeatureProfile = Field(
        default=FeatureProfile.MID,
        description="Capability profile for merge resolution.",
    )


class SkillDescriptionConfig(FeatureDefaultConfig):
    """Configuration for skill description synthesis LLM calls."""


class KnowledgeGraphQueueConfig(BaseModel):
    """Configuration for background KG processing queue."""

    interval_minutes: int = Field(
        default=30,
        ge=1,
        description="How often to process the KG queue (minutes)",
    )
    batch_size: int = Field(
        default=20,
        ge=1,
        description="Max memories to process per KG queue cycle",
    )
    max_deterministic_attempts: int = Field(
        default=3,
        ge=1,
        description="Deterministic KG failures allowed before a memory leaves the queue",
    )


class RecommendToolsConfig(FeatureDefaultConfig):
    """Tool recommendation configuration."""

    enabled: bool = Field(
        default=True,
        description="Enable tool recommendation MCP tool",
    )
    profile: FeatureProfile = Field(
        default=FeatureProfile.MID,
        description="Capability profile for tool recommendations.",
    )

    prompt_path: str | None = Field(
        default=None,
        description="Path to custom recommend tools system prompt (e.g., 'features/recommend_tools')",
    )

    hybrid_rerank_prompt_path: str | None = Field(
        default=None,
        description="Path to custom hybrid re-rank prompt (e.g., 'features/recommend_tools_hybrid')",
    )

    llm_prompt_path: str | None = Field(
        default=None,
        description="Path to custom LLM recommendation prompt (e.g., 'features/recommend_tools_llm')",
    )


class ToolResultOffloadConfig(BaseModel):
    """Configuration for storing oversized MCP tool results out of band."""

    enabled: bool = True
    threshold_chars: int = Field(15_000, ge=1_000, le=10_000_000)
    max_envelope_chars: int = Field(8_000, ge=2_000, le=1_000_000)
    preview_chars: int = Field(2_000, ge=0, le=1_000_000)
    chunk_chars: int = Field(2_000, ge=200, le=100_000)
    max_stored_chars: int = Field(
        2_000_000,
        ge=10_000,
        le=100_000_000,
        description="Hard cap on persisted result size. Over-cap results are not stored.",
    )
    intent_match_limit: int = Field(5, ge=0, le=50)
    retention_days: int = Field(7, ge=1, le=3_650)
    exempt_tools: list[str] = Field(default_factory=list)

    @model_validator(mode="after")
    def validate_size_relationships(self) -> "ToolResultOffloadConfig":
        """Reject configurations that cannot produce a useful bounded envelope."""
        if self.max_envelope_chars >= self.threshold_chars:
            raise ValueError("max_envelope_chars must be less than threshold_chars")
        if self.preview_chars > self.max_envelope_chars:
            raise ValueError("preview_chars cannot exceed max_envelope_chars")
        if self.max_stored_chars < self.threshold_chars:
            raise ValueError("max_stored_chars cannot be less than threshold_chars")
        return self


class ImportMCPServerConfig(FeatureDefaultConfig):
    """MCP server import configuration."""

    enabled: bool = Field(
        default=True,
        description="Enable MCP server import tool",
    )

    prompt_path: str | None = Field(
        default=None,
        description="Path to custom import MCP system prompt (e.g., 'features/import_mcp')",
    )

    github_fetch_prompt_path: str | None = Field(
        default=None,
        description="Path to custom GitHub fetch prompt (e.g., 'features/import_mcp_github')",
    )

    search_fetch_prompt_path: str | None = Field(
        default=None,
        description="Path to custom search fetch prompt (e.g., 'features/import_mcp_search')",
    )


class MetricsConfig(BaseModel):
    """Configuration for metrics and status endpoints."""

    list_limit: int = Field(
        default=10000,
        description="Maximum items to fetch when counting sessions/tasks for metrics. "
        "Set higher for large installs to avoid underreporting. "
        "Use 0 for unbounded (uses COUNT queries instead of list).",
    )

    @field_validator("list_limit")
    @classmethod
    def validate_list_limit(cls, v: int) -> int:
        """Validate list_limit is non-negative."""
        if v < 0:
            raise ValueError("list_limit must be non-negative")
        return v


class ProjectVerificationSynthesisConfig(FeatureDefaultConfig):
    """LLM configuration for project verification command synthesis."""

    profile: FeatureProfile = Field(
        default=FeatureProfile.MID,
        description="Provider-agnostic capability profile for verification synthesis.",
    )
    confidence_threshold: float = Field(
        default=0.75,
        ge=0.0,
        le=1.0,
        description="Minimum AI confidence required to accept a synthesized command.",
    )


class ProjectVerificationConfig(BaseModel):
    """Project verification commands configuration.

    Stores project-specific commands for running tests, type checking, linting, etc.
    Used by task expansion to generate precise validation criteria with actual commands.
    Also used by git hooks to run verification commands at pre-commit, pre-push, etc.
    """

    unit_tests: str | None = Field(
        default=None,
        description="Command to run unit tests (e.g., 'uv run pytest tests/ -v')",
    )
    type_check: str | None = Field(
        default=None,
        description="Command to run type checking (e.g., 'uv run mypy src/')",
    )
    lint: str | None = Field(
        default=None,
        description="Command to run linting (e.g., 'uv run ruff check src/')",
    )
    format: str | None = Field(
        default=None,
        description="Command to check formatting (e.g., 'uv run ruff format --check src/')",
    )
    build: str | None = Field(
        default=None,
        description="Command to verify project build succeeds",
    )
    doc_tests: str | None = Field(
        default=None,
        description="Command to run documentation tests",
    )
    integration: str | None = Field(
        default=None,
        description="Command to run integration tests",
    )
    security: str | None = Field(
        default=None,
        description="Command to run security scanning (e.g., 'bandit -r src/')",
    )
    code_review: str | None = Field(
        default=None,
        description="Command to run AI/automated code review (e.g., 'coderabbit review --ci')",
    )
    custom: dict[str, str] = Field(
        default_factory=dict,
        description="Custom verification commands (name -> command)",
    )

    # Standard field names for lookup
    _standard_fields: tuple[str, ...] = (
        "unit_tests",
        "type_check",
        "lint",
        "format",
        "build",
        "doc_tests",
        "integration",
        "security",
        "code_review",
    )

    def get_command(self, name: str) -> str | None:
        """Get a command by name, checking both standard and custom fields.

        Args:
            name: Command name (e.g., 'lint', 'unit_tests', or custom name)

        Returns:
            The command string if found, None otherwise
        """
        # Check standard fields first
        if name in self._standard_fields:
            return getattr(self, name, None)
        # Check custom commands
        return self.custom.get(name)

    def all_commands(self) -> dict[str, str]:
        """Return all defined commands as a dict.

        Returns:
            Dict mapping command names to command strings (only non-None values)
        """
        result: dict[str, str] = {}
        for field in self._standard_fields:
            if cmd := getattr(self, field, None):
                result[field] = cmd
        result.update(self.custom)
        return result


class ProjectSandboxConfig(BaseModel):
    """Repository-local writable sandbox roots."""

    extra_write_paths: list[str] = Field(default_factory=list)

    model_config = ConfigDict(extra="forbid", strict=True)


class ChatConfig(FeatureDefaultConfig):
    """Chat mode configuration."""

    profile: FeatureProfile = Field(
        default=FeatureProfile.HIGH,
        description="Capability profile for chat sessions.",
    )
    default_mode: str = Field(
        default="plan",
        description="Default chat mode for new sessions. One of: normal, accept_edits, bypass, plan.",
    )
    attachment_max_file_bytes: int = Field(
        default=100_000_000,
        ge=1,
        le=500_000_000,
        description="Maximum size for one uploaded chat attachment in bytes.",
    )
    attachment_max_total_bytes_per_message: int = Field(
        default=2_000_000_000,
        ge=1,
        le=2_147_483_648,
        description="Maximum total size for chat attachments on one message in bytes.",
    )
    attachment_max_files_per_message: int = Field(
        default=20,
        ge=1,
        le=100,
        description="Maximum number of chat attachments accepted on one message.",
    )
    attachment_unbound_retention_hours: int = Field(
        default=24,
        ge=1,
        le=24 * 30,
        description="How long unbound uploaded chat attachments are retained before cleanup.",
    )
    attachment_gc_interval_minutes: int = Field(
        default=60,
        ge=1,
        le=24 * 60,
        description="How often to remove stale unbound uploaded chat attachments.",
    )

    @field_validator("default_mode")
    @classmethod
    def validate_default_mode(cls, v: str) -> str:
        """Validate default_mode is a known chat mode."""
        valid = {"normal", "accept_edits", "bypass", "plan"}
        if v not in valid:
            raise ValueError(f"default_mode must be one of {sorted(valid)}, got '{v}'")
        return v

    @model_validator(mode="after")
    def cap_attachment_total_by_file_product(self) -> "ChatConfig":
        """Reject totals above the configured per-file and file-count product."""
        product_cap = self.attachment_max_file_bytes * self.attachment_max_files_per_message
        if self.attachment_max_total_bytes_per_message > product_cap:
            raise ValueError(
                "attachment_max_total_bytes_per_message cannot exceed "
                "attachment_max_file_bytes * attachment_max_files_per_message"
            )
        return self


class HookStageConfig(BaseModel):
    """Configuration for a single git hook stage."""

    run: list[str] = Field(
        default_factory=list,
        description="List of verification command names to run (e.g., ['lint', 'format'])",
    )
    fail_fast: bool = Field(
        default=True,
        description="Stop on first failure (exit 1) vs run all and report",
    )
    timeout: int = Field(
        default=300,
        description="Timeout in seconds for each command",
    )
    enabled: bool = Field(
        default=True,
        description="Whether this hook stage is active",
    )


class HooksConfig(BaseModel):
    """Git hooks configuration for verification commands.

    Maps git hook stages to verification commands defined in ProjectVerificationConfig.
    """

    pre_commit: HookStageConfig = Field(
        default_factory=HookStageConfig,
        alias="pre-commit",
        description="Pre-commit hook configuration",
    )
    pre_push: HookStageConfig = Field(
        default_factory=HookStageConfig,
        alias="pre-push",
        description="Pre-push hook configuration",
    )
    pre_merge: HookStageConfig = Field(
        default_factory=HookStageConfig,
        alias="pre-merge",
        description="Pre-merge hook configuration (runs before merge commits)",
    )

    model_config = ConfigDict(populate_by_name=True)

    def get_stage(self, stage: str) -> HookStageConfig:
        """Get configuration for a hook stage.

        Args:
            stage: Hook stage name (e.g., 'pre-commit', 'pre-push', 'pre-merge')

        Returns:
            HookStageConfig for the stage
        """
        # Normalize stage name (pre-commit -> pre_commit)
        attr_name = stage.replace("-", "_")
        return getattr(self, attr_name, HookStageConfig())
