"""
Configuration management for Gobby daemon.

Runtime config: DB config_store + Pydantic defaults.
Pre-DB bootstrap: ~/.gobby/bootstrap.yaml.
YAML export: export_config_to_yaml() for backup/migration.
"""

from __future__ import annotations

import logging
import os
import re
from pathlib import Path
from typing import Any, Literal

from pydantic import BaseModel, Field, StrictInt, field_validator, model_validator

from gobby.config._loading import (
    apply_cli_overrides,
    deep_merge,
    expand_env_vars,
    export_config_to_yaml,
    load_yaml,
)

# Internal imports for DaemonConfig fields - NOT re-exported
from gobby.config.agent_build import AgentBuildConfig
from gobby.config.ai import AIConfig
from gobby.config.bin_freshness import BinFreshnessConfig
from gobby.config.bootstrap import DEFAULT_DAEMON_BIND_HOST
from gobby.config.code_index import CodeIndexConfig
from gobby.config.communications import CommunicationsConfig
from gobby.config.cron import CronConfig
from gobby.config.daemon_sandbox import AgentSandboxConfig, DaemonOwnedSandboxConfig
from gobby.config.database_concurrency import DatabaseConcurrencyConfig
from gobby.config.extensions import HookExtensionsConfig
from gobby.config.feature_base import iter_feature_default_configs, validate_feature_candidates
from gobby.config.features import (
    ChatConfig,
    ImportMCPServerConfig,
    KnowledgeGraphQueueConfig,
    MergeResolutionConfig,
    MetricsConfig,
    ProjectVerificationConfig,
    ProjectVerificationSynthesisConfig,
    RecommendToolsConfig,
    SkillDescriptionConfig,
    ToolResultOffloadConfig,
    ToolSummarizerConfig,
)
from gobby.config.hooks import (
    HOOK_TRANSPORT_WINDOW_SECONDS,
    CodexHookObservationConfig,
    HookTimeoutConfig,
)
from gobby.config.hub_backup import HubBackupConfig
from gobby.config.indexing import IndexingConfig
from gobby.config.logging import LoggingSettings, common_log_parent
from gobby.config.node_reports import NodeReportsConfig
from gobby.config.persistence import (
    DatabasesConfig,
    EmbeddingsConfig,
    MemoryBackupConfig,
    MemoryConfig,
)
from gobby.config.pipelines import PipelineConfig
from gobby.config.postgres_pool import PostgresPoolConfig
from gobby.config.provider_capabilities import ProviderCapabilitiesConfig
from gobby.config.servers import MCPClientProxyConfig, WebSocketSettings
from gobby.config.sessions import (
    ContextHandoffConfig,
    MessageTrackingConfig,
    SessionFeedbackConfig,
    SessionLifecycleConfig,
    SessionSummaryConfig,
)
from gobby.config.skills import SkillsConfig
from gobby.config.system_loops import SystemLoopsConfig
from gobby.config.tasks import GobbyTasksConfig, WorkflowConfig
from gobby.config.terminal_host import TerminalHostConfig
from gobby.config.terminals import TerminalConfig
from gobby.config.ui import (
    ToolApprovalConfig,
    UIConfig,
)
from gobby.config.ui import (
    ToolApprovalPolicy as ToolApprovalPolicy,
)
from gobby.config.validation_detection import (
    ValidationDetectionConfig,
    default_validation_detection_config,
)
from gobby.config.voice import VoiceConfig
from gobby.hooks.effect_deadline import BLOCKING_EFFECT_BUDGET_SECONDS
from gobby.search.models import SearchConfig
from gobby.telemetry.config import TelemetrySettings

__all__ = [
    "DaemonConfig",
    "GobbyTasksConfig",
    "WorkflowConfig",
    "deep_merge",
    "expand_env_vars",
    "load_yaml",
    "apply_cli_overrides",
    "export_config_to_yaml",
]

logger = logging.getLogger(__name__)

_TEST_LOG_PATH_ENV_VARS = (
    "GOBBY_LOGGING_CLIENT",
    "GOBBY_LOGGING_CLIENT_ERROR",
    "GOBBY_LOGGING_CLIENT_STDERR",
    "GOBBY_LOGGING_MCP_SERVER",
    "GOBBY_LOGGING_MCP_CLIENT",
    "GOBBY_LOGGING_HOOK_MANAGER",
)


def _apply_test_logging_overrides(config_dict: dict[str, Any]) -> None:
    """Apply test-safe logging directory overrides."""
    configured_dir = os.environ.get("GOBBY_LOGGING_DIR")
    legacy_paths = {
        name: value
        for name in _TEST_LOG_PATH_ENV_VARS
        if (value := os.environ.get(name)) is not None
    }
    legacy_dir = common_log_parent(legacy_paths) if legacy_paths else None

    if configured_dir is not None and legacy_dir is not None:
        resolved_configured_dir = Path(configured_dir).expanduser()
        if resolved_configured_dir != legacy_dir:
            details = ", ".join(
                [f"GOBBY_LOGGING_DIR={configured_dir!r}"]
                + [f"{name}={value!r}" for name, value in legacy_paths.items()]
            )
            raise ValueError(f"Conflicting test log directories: {details}")

    resolved_dir = configured_dir if configured_dir is not None else legacy_dir
    if resolved_dir is not None:
        logging_config = config_dict.setdefault("logging", {})
        if not isinstance(logging_config, dict):
            raise ValueError("logging config must be a mapping")
        logging_config["dir"] = str(resolved_dir)


_MCP_ALLOWED_HOST_PATTERN = re.compile(
    r"(?:\[[0-9a-f:.]+\]|[a-z0-9-]+(?:\.[a-z0-9-]+)*)(?::(?:[0-9]{1,5}|\*))?"
)


TAILSCALE_FUNNEL_PORTS: frozenset[int] = frozenset({443, 8443, 10000})


class UiExposureConfig(BaseModel):
    """Tailscale Serve exposure of the Web UI root (`/`). Off until the operator records it."""

    mode: Literal["off", "tailnet"] = Field(
        default="off",
        description="'tailnet' serves the UI on this node's tailnet-only HTTPS port.",
    )
    port: int = Field(
        default=443,
        ge=1,
        le=65535,
        description="HTTPS port for the tailnet-only Web UI. Keep it off the MCP Funnel port.",
    )


class McpExposureConfig(BaseModel):
    """Tailscale Serve exposure of the /mcp route only. Off until the operator records it."""

    mode: Literal["off", "tailnet", "funnel"] = Field(
        default="off",
        description="'tailnet' serves /mcp to the tailnet; 'funnel' also publishes it publicly.",
    )
    port: int = Field(
        default=443,
        ge=1,
        le=65535,
        description="HTTPS port for the /mcp route. Funnel accepts only 443, 8443 or 10000.",
    )

    @model_validator(mode="after")
    def _funnel_port_is_allowed(self) -> McpExposureConfig:
        if self.mode == "funnel" and self.port not in TAILSCALE_FUNNEL_PORTS:
            raise ValueError(
                f"mcp_exposure.port {self.port} cannot be published with Funnel; "
                "use 443, 8443 or 10000"
            )
        return self


class DaemonConfig(BaseModel):
    """
    Main configuration for Gobby daemon.

    ConfigRuntime owns revisioned runtime snapshots built from the registry and
    database overrides. Restart-bound topology and authentication settings are
    projected once from ~/.gobby/bootstrap.yaml during daemon startup.

    Note: machine_id is stored separately in ~/.gobby/machine_id
    """

    model_config = {"populate_by_name": True, "extra": "ignore"}

    @model_validator(mode="before")
    @classmethod
    def reject_removed_config_sections(cls, data: Any) -> Any:
        """Reject removed config sections explicitly."""
        if isinstance(data, dict):
            if "conductor" in data:
                raise ValueError(
                    "conductor config has been removed. Remove the top-level conductor section."
                )
            for removed_key in ("memory_recall_helper", "memory_recall"):
                if removed_key in data:
                    raise ValueError(
                        f"{removed_key} config has been removed. Automatic memory recall "
                        "injection no longer exists; agents search gobby-memory directly."
                    )
            if "memory_usefulness" in data:
                raise ValueError(
                    "memory_usefulness config has been removed with the recall-signal "
                    "stack. Remove the top-level memory_usefulness section."
                )
            if "memory_sync" in data:
                raise ValueError("memory_sync config has been removed. Use memory_backup instead.")
            if "local" in data:
                raise ValueError(
                    "local config has been removed. Use ai.generation.endpoints.<name> instead."
                )
        return data

    # Daemon settings
    daemon_port: int = Field(
        default=60887,
        description="Port for daemon to listen on",
    )
    bind_host: str = Field(
        default=DEFAULT_DAEMON_BIND_HOST,
        description="Host/IP to bind servers to. Use '127.0.0.1' for local-only access, "
        "'0.0.0.0' for all interfaces, or a specific IP (e.g., Tailscale IP) for restricted access.",
    )
    datastore_mode: Literal["local", "remote"] = Field(
        default="local",
        description="Whether this machine owns the datastore stack or connects to a remote hub.",
    )
    files_home: str | None = Field(
        default=None,
        description="Absolute hub files bind directory. Local mode only.",
        exclude=True,
    )
    hub_daemon_url: str | None = Field(
        default=None,
        description="HTTP origin of the files-owner daemon. Remote mode only.",
        exclude=True,
    )
    daemon_health_check_interval: float = Field(
        default=10.0,
        description="Daemon health check interval in seconds",
    )
    runtime_handshake_timeout_seconds: float = Field(
        default=30.0,
        description="Seconds a managed runtime waits for the daemon's runtime handshake. "
        "Runtimes use the default for a value that is not above 0 and at most 300.",
    )
    runtime_grant_lifetime_seconds: int = Field(
        default=3600,
        ge=1,
        le=86400,
        description="Seconds a native runtime grant, and the database credential it carries, "
        "stays valid after issue. The native daemon uses the default for a missing value.",
    )
    test_mode: bool = Field(
        default=False,
        description="Run daemon in test mode (enables test endpoints)",
    )
    cors_origins: list[str] = Field(
        default_factory=lambda: ["http://localhost:*", "https://localhost:*"],
        description="Allowed CORS origins. Defaults to localhost only. "
        "Add your Tailscale hostname (e.g., 'https://myhost.tail*.ts.net') for remote access.",
    )
    http_body_drain_timeout_ms: StrictInt = Field(
        default=1000,
        ge=1,
        le=2000,
        description="Milliseconds the front door waits to discard a request body its handler "
        "answered without reading, so the connection stays open for the next request. A body "
        "still arriving after this is dropped and its connection closed. Read at daemon start.",
    )
    mcp_allowed_hosts: list[str] = Field(
        default_factory=list,
        description="Extra Host header values accepted on the /mcp HTTP route while the daemon "
        "binds loopback, for example 'myhost.tail4125a0.ts.net' behind Tailscale Funnel. Each "
        "value must equal the forwarded Host header; append ':*' to accept any port. Bearer "
        "auth still applies to every request.",
    )
    ui_exposure: UiExposureConfig = Field(
        default_factory=UiExposureConfig,
        description="Tailnet-only Tailscale Serve exposure of the Web UI. Off by default.",
    )
    mcp_exposure: McpExposureConfig = Field(
        default_factory=McpExposureConfig,
        description="Path-only /mcp Tailscale Serve exposure, tailnet-only or published with "
        "Funnel. Off by default; Funnel is never enabled unless the operator records it.",
    )

    @model_validator(mode="after")
    def _ui_and_funnel_ports_differ(self) -> DaemonConfig:
        # Funnel is per host:port, so a Funnel port may carry only /mcp, never the UI root.
        if (
            self.mcp_exposure.mode == "funnel"
            and self.ui_exposure.mode == "tailnet"
            and self.ui_exposure.port == self.mcp_exposure.port
        ):
            raise ValueError(
                f"ui_exposure.port {self.ui_exposure.port} is the Funnel port for /mcp; "
                "the tailnet UI must use a different port"
            )
        return self

    # Hub connection settings
    hub_backend: Literal["postgres"] = Field(
        default="postgres",
        description=(
            'hub_backend (Literal["postgres"]) selected by bootstrap.yaml; only "postgres" '
            "is supported; use `gobby postgres install`."
        ),
    )
    database_url: str | None = Field(
        default=None,
        description="PostgreSQL DSN selected by bootstrap.yaml when hub_backend is postgres.",
        exclude=True,
    )
    postgres_pool: PostgresPoolConfig = Field(
        default_factory=PostgresPoolConfig,
        description="PostgreSQL client pool settings selected by bootstrap.yaml.",
        exclude=True,
    )
    database_concurrency: DatabaseConcurrencyConfig = Field(
        default_factory=DatabaseConcurrencyConfig,
        description="Restart-required single-daemon database concurrency limits.",
    )

    # Sub-configs
    websocket: WebSocketSettings = Field(
        default_factory=WebSocketSettings,
        description="WebSocket server configuration",
    )
    telemetry: TelemetrySettings = Field(
        default_factory=TelemetrySettings,
        description="OpenTelemetry tracing and metrics configuration",
    )
    logging: LoggingSettings = Field(
        default_factory=LoggingSettings,
        description="Application and runtime logging configuration",
    )
    session_summary: SessionSummaryConfig = Field(
        default_factory=SessionSummaryConfig,
        description="Session summary generation configuration",
    )
    mcp_client_proxy: MCPClientProxyConfig = Field(
        default_factory=MCPClientProxyConfig,
        description="MCP client proxy configuration",
    )
    gobby_tasks: GobbyTasksConfig = Field(
        default_factory=GobbyTasksConfig,
        alias="gobby-tasks",
        serialization_alias="gobby-tasks",
        description="gobby-tasks internal MCP server configuration",
    )

    web_chat_sandbox: DaemonOwnedSandboxConfig = Field(
        default_factory=lambda: DaemonOwnedSandboxConfig(
            backend="srt",
            allow_network=False,
            allow_git_network=True,
            allow_package_registries=True,
        ),
        description="Daemon-owned sandbox defaults for web chat runtimes.",
    )
    agent_sandbox: AgentSandboxConfig = Field(
        default_factory=lambda: AgentSandboxConfig(
            backend="srt",
            allow_network=False,
        ),
        description="Daemon-owned sandbox defaults for spawned agent runtimes.",
    )
    agent_build: AgentBuildConfig = Field(
        default_factory=AgentBuildConfig,
        description="Where agent Cargo build folders are written.",
    )
    communications: CommunicationsConfig = Field(
        default_factory=CommunicationsConfig,
        description="Communications channel configuration",
    )
    hub_backup: HubBackupConfig = Field(
        default_factory=HubBackupConfig,
        description="Native hub backup timing limits",
    )
    recommend_tools: RecommendToolsConfig = Field(
        default_factory=RecommendToolsConfig,
        description="Tool recommendation configuration",
    )
    tool_result_offload: ToolResultOffloadConfig = Field(
        default_factory=ToolResultOffloadConfig,
        description="Oversized tool-result offload configuration",
    )
    tool_summarizer: ToolSummarizerConfig = Field(
        default_factory=ToolSummarizerConfig,
        description="Tool description summarization configuration",
    )
    import_mcp_server: ImportMCPServerConfig = Field(
        default_factory=ImportMCPServerConfig,
        description="MCP server import configuration",
    )
    knowledge_graph_queue: KnowledgeGraphQueueConfig = Field(
        default_factory=KnowledgeGraphQueueConfig,
        description="Background knowledge graph processing queue configuration",
    )
    hook_extensions: HookExtensionsConfig = Field(
        default_factory=HookExtensionsConfig,
        description="Hook extensions configuration",
    )
    workflow: WorkflowConfig = Field(
        default_factory=WorkflowConfig,
        description="Workflow engine configuration",
    )
    hooks: HookTimeoutConfig = Field(
        default_factory=HookTimeoutConfig,
        description="Coordinated daemon and provider hook timeout configuration",
    )
    codex_hook_observations: CodexHookObservationConfig = Field(
        default_factory=CodexHookObservationConfig,
        description="Read budgets for local Codex hook observations",
    )
    databases: DatabasesConfig = Field(
        default_factory=DatabasesConfig,
        description="Shared database connections (Qdrant, FalkorDB)",
    )
    embeddings: EmbeddingsConfig = Field(
        default_factory=EmbeddingsConfig,
        description="Embedding model configuration (shared by memory, tools, code index)",
    )
    ai: AIConfig = Field(
        default_factory=AIConfig,
        description="Daemon-owned AI generation configuration",
    )
    memory: MemoryConfig = Field(
        default_factory=MemoryConfig,
        description="Memory system configuration",
    )
    memory_backup: MemoryBackupConfig = Field(
        default_factory=MemoryBackupConfig,
        description="Memory JSONL backup configuration",
    )
    skills: SkillsConfig = Field(
        default_factory=SkillsConfig,
        description="Skills injection configuration",
    )
    message_tracking: MessageTrackingConfig = Field(
        default_factory=MessageTrackingConfig,
        description="Session message tracking configuration",
    )
    session_lifecycle: SessionLifecycleConfig = Field(
        default_factory=SessionLifecycleConfig,
        description="Session lifecycle management configuration",
    )
    session_feedback: SessionFeedbackConfig = Field(
        default_factory=SessionFeedbackConfig,
        description="Gobby-experience survey capture configuration",
    )
    context_handoff: ContextHandoffConfig = Field(
        default_factory=ContextHandoffConfig,
        description="Context-pressure handoff thresholds and warning cadence",
    )
    metrics: MetricsConfig = Field(
        default_factory=MetricsConfig,
        description="Metrics and status endpoint configuration",
    )
    verification_defaults: ProjectVerificationConfig = Field(
        default_factory=ProjectVerificationConfig,
        description="Default verification commands for projects without auto-detected config",
    )
    project_verification_synthesis: ProjectVerificationSynthesisConfig = Field(
        default_factory=ProjectVerificationSynthesisConfig,
        description="LLM synthesis configuration for project verification refresh",
    )
    validation_detection: ValidationDetectionConfig = Field(
        default_factory=default_validation_detection_config,
        description="Validation command detection matchers for completion evidence",
    )
    search: SearchConfig = Field(
        default_factory=SearchConfig,
        description="Unified search configuration with embedding fallback",
    )
    ui: UIConfig = Field(
        default_factory=UIConfig,
        description="Web UI configuration",
    )
    terminals: TerminalConfig = Field(
        default_factory=TerminalConfig,
        description="Backend-neutral terminal spawn and in-doubt configuration",
    )
    terminal_host: TerminalHostConfig = Field(
        default_factory=TerminalHostConfig,
        description="gterm host supervision configuration",
    )
    cron: CronConfig = Field(
        default_factory=CronConfig,
        description="Cron scheduler configuration",
    )
    system_loops: SystemLoopsConfig = Field(
        default_factory=SystemLoopsConfig,
        description="Daemon-owned system loop configuration",
    )
    pipelines: PipelineConfig = Field(
        default_factory=PipelineConfig,
        description="Pipeline execution configuration",
    )
    voice: VoiceConfig = Field(
        default_factory=VoiceConfig,
        description="Voice chat configuration (STT + TTS)",
    )
    tool_approval: ToolApprovalConfig = Field(
        default_factory=ToolApprovalConfig,
        description="Tool approval UI configuration for web chat",
    )
    chat: ChatConfig = Field(
        default_factory=ChatConfig,
        description="Chat mode configuration (default mode for new sessions)",
    )
    merge_resolution: MergeResolutionConfig = Field(
        default_factory=MergeResolutionConfig,
        description="Merge conflict resolution LLM configuration",
    )
    skill_description: SkillDescriptionConfig = Field(
        default_factory=SkillDescriptionConfig,
        description="Skill description synthesis LLM configuration",
    )
    context_window_overrides: dict[str, int] = Field(
        default_factory=dict,
        description="Override context window sizes by model substring match (e.g., {'opus': 1000000})",
    )
    code_index: CodeIndexConfig = Field(
        default_factory=CodeIndexConfig,
        description="Native AST-based code indexing configuration",
    )
    indexing: IndexingConfig = Field(
        default_factory=IndexingConfig,
        description="Code indexing behavior.",
    )
    node_reports: NodeReportsConfig = Field(
        default_factory=NodeReportsConfig,
        description="Byte budgets for node run reports.",
    )
    bin_freshness: BinFreshnessConfig = Field(
        default_factory=BinFreshnessConfig,
        description="Managed native binary freshness checks.",
    )
    provider_capabilities: ProviderCapabilitiesConfig = Field(
        default_factory=ProviderCapabilitiesConfig,
        description="Provider capability catalog refresh.",
    )
    max_active_agents: int = Field(
        default=20,
        ge=1,
        le=1000,
        description="Maximum active agents per project.",
    )
    clones_dir: str = Field(
        default="~/.gobby/clones",
        description="Base directory for git clones (survives reboots, unlike /tmp).",
    )
    worktrees_dir: str = Field(
        default="~/.gobby/worktrees",
        description="Base directory for git worktrees (survives reboots, unlike /tmp).",
    )

    def get_tool_result_offload_config(self) -> ToolResultOffloadConfig:
        """Get tool_result_offload configuration."""
        return self.tool_result_offload

    def get_import_mcp_server_config(self) -> ImportMCPServerConfig:
        """Get import_mcp_server configuration."""
        return self.import_mcp_server

    def get_gobby_tasks_config(self) -> GobbyTasksConfig:
        """Get gobby-tasks configuration."""
        return self.gobby_tasks

    def get_verification_defaults(self) -> ProjectVerificationConfig:
        """Get default verification commands configuration."""
        return self.verification_defaults

    def get_search_config(self) -> SearchConfig:
        """Get search configuration."""
        return self.search

    @field_validator("mcp_allowed_hosts")
    @classmethod
    def validate_mcp_allowed_hosts(cls, values: list[str]) -> list[str]:
        """Accept only Host header values: no scheme, path, wildcard host, or uppercase."""
        for value in values:
            if _MCP_ALLOWED_HOST_PATTERN.fullmatch(value) is None:
                raise ValueError(
                    f"mcp_allowed_hosts entry {value!r} must be a lowercase Host header value "
                    "such as 'myhost.tail4125a0.ts.net' or 'myhost.tail4125a0.ts.net:8443' "
                    "(no scheme or path); append ':*' to accept any port"
                )
        return values

    @field_validator("daemon_port")
    @classmethod
    def validate_port(cls, v: int) -> int:
        """Validate port number is in valid range."""
        if not (1024 <= v <= 65535):
            raise ValueError("Port must be between 1024 and 65535")
        return v

    @field_validator("daemon_health_check_interval")
    @classmethod
    def validate_health_check_interval(cls, v: float) -> float:
        """Validate health check interval is in valid range."""
        if not (1.0 <= v <= 300.0):
            raise ValueError("daemon_health_check_interval must be between 1.0 and 300.0 seconds")
        return v

    @model_validator(mode="after")
    def validate_hook_timeout_order(self) -> DaemonConfig:
        """Require each enclosing hook layer to outlive the work it contains.

        The ghook transport window is a fixed member of this ladder rather than a
        configurable one: past it the client stops waiting and decides for itself,
        so a daemon timeout above it can never produce the gated decision it exists
        to produce. The shared blocking-effect budget anchors the bottom, and the
        gap above it leaves room for the RTK proxy stage's reservation.
        """
        timeouts = (
            BLOCKING_EFFECT_BUDGET_SECONDS,
            self.workflow.timeout,
            self.hooks.adapter_timeout,
            HOOK_TRANSPORT_WINDOW_SECONDS,
            self.hooks.provider_timeout,
        )
        if not all(inner < outer for inner, outer in zip(timeouts, timeouts[1:], strict=False)):
            raise ValueError(
                "Hook timeouts must satisfy "
                f"blocking-effect budget ({BLOCKING_EFFECT_BUDGET_SECONDS:g}s) "
                "< workflow.timeout < hooks.adapter_timeout "
                f"< ghook transport window ({HOOK_TRANSPORT_WINDOW_SECONDS:g}s) "
                "< hooks.provider_timeout"
            )
        return self

    @model_validator(mode="after")
    def apply_generation_profile_defaults(self) -> DaemonConfig:
        """Apply global profile defaults to feature configs with omitted candidates."""
        profile_defaults = self.ai.generation.profile_defaults
        if not profile_defaults:
            return self
        for feature_config in iter_feature_default_configs(self):
            if not feature_config._candidates_omitted:
                continue
            candidates = profile_defaults.get(feature_config.profile)
            if candidates is not None:
                feature_config.candidates = validate_feature_candidates(candidates)
        return self
