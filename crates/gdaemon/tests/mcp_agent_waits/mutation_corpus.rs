use super::*;

#[test]
fn stop_agent_matches_python() -> anyhow::Result<()> {
    fixture(async |_, registry, _| {
        let result = call(&registry, "stop_agent", json!({"run_id": MISSING})).await;
        assert_eq!(
            result,
            json!({"success": false, "error": format!("Agent run {MISSING} not found")})
        );
    })
}

#[test]
fn kill_agent_matches_python() -> anyhow::Result<()> {
    fixture(async |_, registry, _| {
        let result = call(
            &registry,
            "kill_agent",
            json!({"run_id": ACTIVE, "signal": "invalid"}),
        )
        .await;
        assert_eq!(
            result,
            json!({
                "success": false,
                "error": "Invalid signal 'INVALID'. Allowed: HUP, INT, KILL, QUIT, TERM"
            })
        );
    })
}

#[test]
fn end_agent_run_matches_python() -> anyhow::Result<()> {
    fixture(async |_, registry, _| {
        let result = call_in(
            &registry, None, "end_agent_run",
            json!({"current_state": "Synthetic work is complete", "next_steps": ["Review the changes"]}),
            None,
        ).await;
        assert_eq!(
            result,
            json!({"success": false, "error": "No active session context available"})
        );
    })
}

#[test]
fn unregister_agent_matches_python() -> anyhow::Result<()> {
    fixture(async |_, registry, _| {
        let result = call(&registry, "unregister_agent", json!({"run_id": FINISHED})).await;
        assert_eq!(
            result,
            json!({"success": true, "message": format!("Agent {FINISHED} already in status success")})
        );
    })
}

#[test]
fn cancel_stale_helpers_matches_python() -> anyhow::Result<()> {
    fixture(async |_, registry, _| {
        let result = call(
            &registry,
            "cancel_stale_helpers",
            json!({"parent_session_id": SESSION, "agent_name": "synthetic-helper"}),
        )
        .await;
        assert_eq!(
            result,
            json!({"success": true, "cancelled": [], "errors": [], "count": 0})
        );
    })
}

#[test]
fn checkpoint_agent_worktree_matches_python() -> anyhow::Result<()> {
    fixture(async |_, registry, _| {
        let result = call_in(
            &registry,
            None,
            "checkpoint_agent_worktree",
            json!({"run_id": FINISHED}),
            None,
        )
        .await;
        assert_eq!(
            result,
            json!({
                "success": false,
                "error": "No active coordinator session context",
                "error_code": "session_required",
            })
        );
    })
}
