"""Case files of the hooks family in manifest order, written by the recorder's --pins."""

HOOKS: tuple[str, ...] = (
    "hooks_fence_operator_unpinned.json",
    "hooks_fence_operator_mismatch.json",
    "hooks_fence_agent_run_unfenced.json",
    "hooks_inject_context_applied.json",
    "hooks_set_variable_applied.json",
    "hooks_pre_tool_close_task_blocked.json",
    "hooks_stop_claimed_blocked.json",
    "hooks_session_end_lock_label.json",
    "hooks_after_agent_applied.json",
    "hooks_v2_notification_ok.json",
)
