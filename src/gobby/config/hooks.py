"""Hook timeout and additionalContext budget configuration."""

from pydantic import BaseModel, Field, StrictInt, field_validator

# Mirrors ``POST_TIMEOUT`` in ``crates/ghook/src/transport.rs``. This is the only
# hook deadline the daemon does not own: once it passes, ghook stops waiting and
# decides on its own, and no CLI treats a before-tool hook as critical, so the
# command runs entirely ungated. Every daemon-side hook timeout must therefore
# expire inside this window, or the daemon's own degradation never runs.
HOOK_TRANSPORT_WINDOW_SECONDS = 30.0


class CodexHookObservationConfig(BaseModel):
    """Read budgets for an admitted local Codex rollout."""

    pending_bytes: int = Field(
        default=16 * 1024 * 1024,
        gt=0,
        description=(
            "Retired from use by #27188; kept until the Python config model retires. Bounds nothing"
        ),
    )
    tail_bytes: int = Field(
        default=1024 * 1024,
        gt=0,
        description="Maximum rollout tail size for completed commands and reasoning effort",
    )
    rollout_reader_max_entries: int = Field(
        default=64,
        gt=0,
        description="Rollouts whose verified prefix stays cached for pending shell workdir proof",
    )
    pending_record_retries: int = Field(
        default=2,
        ge=0,
        le=5,
        description="Re-reads of a rollout whose pending shell record may still be mid-write",
    )
    pending_record_retry_interval_ms: int = Field(
        default=200,
        ge=0,
        le=1000,
        description="Milliseconds between pending shell record re-reads",
    )


def _require_context_limit_floor(value: int) -> int:
    """Reject a limit below the minimum derived from the context label bound. Nothing is clamped."""
    # Imported here: the llm package imports this config module, so a top-level import cycles.
    from gobby.llm.sdk_utils import MAX_CONTEXT_LABEL_CHARS, minimum_additional_context_limit

    minimum = minimum_additional_context_limit()
    if value < minimum:
        raise ValueError(
            f"additional context limit {value} is below the minimum {minimum}, derived from "
            f"the {MAX_CONTEXT_LABEL_CHARS}-character context label bound"
        )
    return value


class HookTimeoutConfig(BaseModel):
    """Hook execution limits and quarantine retention settings."""

    quarantine_interval_seconds: int = Field(
        default=3600,
        ge=5,
        le=31_536_000,
        description="Seconds between node-local hook quarantine retention passes.",
    )
    quarantine_retention_seconds: int = Field(
        default=86_400,
        ge=1,
        le=31_536_000,
        description="Age in seconds before node-local quarantined hook files can be pruned.",
    )
    quarantine_scan_limit: int = Field(
        default=100_000,
        ge=1,
        le=100_000,
        description="Maximum entries examined per node-local hook quarantine retention pass.",
    )
    quarantine_sidecar_bytes: int = Field(
        default=65_536,
        ge=128,
        le=1_048_576,
        description="Maximum sidecar bytes read for each node-local hook quarantine record.",
    )

    adapter_timeout: float = Field(
        default=26.0,
        gt=0,
        description=(
            "Daemon endpoint timeout in seconds for synchronous hook execution. "
            "Must expire inside the ghook transport window so the daemon answers "
            "before the client stops waiting."
        ),
    )
    provider_timeout: int = Field(
        default=120,
        gt=0,
        description="Provider hook timeout in seconds emitted by supported installers.",
    )
    agy_acp_guard_timeout_ms: int = Field(
        default=30_000,
        ge=1,
        le=30_000,
        description="AGY ACP receipt deadline in milliseconds, leaving time for the guard to deny.",
    )
    codex_thread_action_timeout_ms: int = Field(
        default=5_000,
        ge=500,
        le=30_000,
        description="Maximum duration in milliseconds for one Codex thread wake or stop action.",
    )
    hold_answer_margin_seconds: float = Field(
        default=30.0,
        gt=0,
        le=300,
        description=(
            "Seconds an AGY web chat tool hook waits beyond the 300-second approval hold. "
            "The hook client accepts at most 600 seconds in total. The limit AGY itself "
            "enforces changes only with the next gobby install."
        ),
    )
    inline_mcp_wait_seconds: float = Field(
        default=10.0,
        gt=0,
        le=30,
        description="Maximum hook wait for an inline MCP call, capped by the effect's limit.",
    )
    inline_mcp_shared_timeout_seconds: float = Field(
        default=30.0,
        gt=0,
        le=120,
        description="Timeout in seconds for a shared inline MCP execution.",
    )
    inline_mcp_credential_ttl_seconds: int = Field(
        default=30,
        ge=1,
        le=60,
        description="Lifetime in seconds of a per-call credential for inline MCP compatibility.",
    )
    compact_ghost_wait_seconds: float = Field(
        default=5.0,
        gt=0,
        le=10,
        description=(
            "Seconds a native compact start or recovery waits for an empty leftover session "
            "that another writer is using, before it keeps that session. One hook can wait "
            "twice. Python's own dispatcher does not read it."
        ),
    )
    additional_context_limit: int = Field(
        default=9_950,
        description=(
            "Default additionalContext character limit for hook injection. "
            "Claude Code / Agent SDK hard-truncates at 10K; keep the default "
            "slightly below that. Raise a provider override when its CLI limit grows."
        ),
    )
    additional_context_limits: dict[str, int] = Field(
        default_factory=dict,
        description=(
            "Per-provider additionalContext character limits keyed by session "
            "source (claude, grok, codex, droid, agy). Unset providers "
            "use additional_context_limit."
        ),
    )
    pending_message_context_budget: int = Field(
        default=6_500,
        gt=0,
        description="Maximum characters of pending inter-session messages in a Native hook answer.",
    )
    pending_message_inline_limit: int = Field(
        default=2_000,
        gt=0,
        description="Maximum characters of a pending message body before a Native hook uses a reference.",
    )
    grok_pending_message_selection: int = Field(
        default=16,
        gt=0,
        description="Maximum pending inter-session messages considered for one Native Grok briefing.",
    )
    claude_saved_result_bytes: int = Field(
        default=16 * 1024 * 1024,
        gt=0,
        description=(
            "Largest saved Claude MCP result, in bytes, that the native hook door reads "
            "back in place of its notice. A larger result keeps the notice."
        ),
    )
    edit_claim_wait_ms: int = Field(
        default=250,
        gt=0,
        description=(
            "Milliseconds per attempt to hold a claimed task row for structured edit "
            "attribution in the native hook door. Each attempt is capped by the hook "
            "settlement cutoff."
        ),
    )
    blocking_call_reserve: float = Field(
        default=2.0,
        ge=0,
        description=(
            "Seconds the native hook door keeps free at the end of adapter_timeout, so a "
            "required rule call that runs out of time still blocks instead of timing the "
            "hook out. Python's own dispatcher does not read it. The default was chosen, "
            "not measured."
        ),
    )
    codex_window_code_lifetime_seconds: float = Field(
        default=10.0,
        gt=0,
        le=60,
        description=(
            "Seconds a printed Codex window code may link its thread to a pane after it was "
            "made. Python does not read it."
        ),
    )
    codex_window_search_seconds: float = Field(
        default=8.0,
        gt=0,
        le=10,
        description=(
            "Seconds the daemon looks for a Codex window code on the panes after the hook's "
            "answer went out. Python does not read it."
        ),
    )
    codex_window_failed_proofs: int = Field(
        default=3,
        gt=0,
        le=100,
        description=(
            "Failed links in a row after which a Codex thread gets no window code until it "
            "starts again. Python does not read it."
        ),
    )
    codex_window_panes_at_once: int = Field(
        default=4,
        gt=0,
        le=16,
        description=(
            "Panes read at once while the daemon looks for a Codex window code. Python does "
            "not read it."
        ),
    )
    codex_window_screen_lines: int = Field(
        default=400,
        gt=0,
        le=10_000,
        description=(
            "Lines read from the end of each pane while the daemon looks for a Codex window "
            "code. Python does not read it."
        ),
    )
    composer_submit_wait_seconds: float = Field(
        default=120.0,
        gt=0,
        le=600,
        description=(
            "Seconds a prompt's submit record waits for a Python worker while none is serving. "
            "A typed wake with no submit record for this long raises the seat's attention item."
        ),
    )
    terminal_probe_timeout_ms: int = Field(
        default=100,
        ge=1,
        le=1000,
        description=(
            "Milliseconds a native hook may spend proving that its CLI runs in the pane it "
            "reports. Over it the stored pane stays as it is. Python does not read it."
        ),
    )
    terminal_probe_max_threads: int = Field(
        default=4,
        ge=1,
        le=16,
        description=(
            "Threads that all pane proofs of native hooks may hold together. While each of them "
            "hangs, a further proof starts none and the stored pane stays as it is. A change "
            "needs a daemon restart. Python does not read it."
        ),
    )

    hook_inbox_barrier_budget_seconds: float = Field(
        default=5.0,
        gt=0,
        description="Seconds the native hook inbox barrier waits without progress.",
    )
    hook_inbox_barrier_hard_limit_seconds: float = Field(
        default=60.0,
        gt=0,
        description="Maximum seconds the native hook inbox barrier waits even with progress.",
    )
    hook_inbox_barrier_poll_ms: StrictInt = Field(
        default=50,
        ge=1,
        description="Milliseconds between native hook inbox barrier polls.",
    )

    @field_validator("additional_context_limit")
    @classmethod
    def require_context_limit_floor(cls, value: int) -> int:
        return _require_context_limit_floor(value)

    @field_validator("additional_context_limits")
    @classmethod
    def normalize_additional_context_limits(cls, value: dict[str, int]) -> dict[str, int]:
        normalized: dict[str, int] = {}
        for raw_key, raw_limit in value.items():
            key = raw_key.strip().casefold()
            if not key:
                raise ValueError("provider key must be non-empty")
            _require_context_limit_floor(raw_limit)
            if key in normalized:
                raise ValueError(f"duplicate provider key after normalization: {key}")
            normalized[key] = raw_limit
        return normalized
