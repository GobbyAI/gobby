mod support;

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use gobby_sessions::progress::{
    ProgressKind, classify_tool_call, classify_tool_start, is_stagnant, prune_older_than,
    recent_events, record_event,
};
use serde_json::json;
use support::{SESSION, with_session};

#[test]
fn loop_progress_classifies_and_cleans_like_python() -> Result<()> {
    with_session("active", async |pool| {
        let now = DateTime::parse_from_rfc3339("2026-02-01T00:00:00+00:00")?.with_timezone(&Utc);
        let boundary = now - TimeDelta::days(7);
        let old = classify_tool_call(
            "Bash",
            &json!({"command": "uv run pytest tests/worker/test_worker_ops.py"}),
            &json!("1 passed"),
            boundary - TimeDelta::seconds(1),
        );
        assert_eq!(old.kind, ProgressKind::TestPassed);
        record_event(&pool, SESSION, old).await?;

        let wait = json!({"tool_name": "wait_for_coordination"});
        let started = classify_tool_start("mcp__gobby__call_tool", &wait, boundary);
        assert_eq!(started.kind, ProgressKind::ToolStarted);
        assert_eq!(
            started.details["effective_tool_name"],
            "wait_for_coordination"
        );
        assert_eq!(started.details["is_passive_wait"], true);
        let started = record_event(&pool, SESSION, started).await?;
        assert_eq!(started.details["consecutive_passive_waits"], 0);
        let complete = classify_tool_call(
            "mcp__gobby__call_tool",
            &wait,
            &json!({"outcome": "replied"}),
            now,
        );
        let complete = record_event(&pool, SESSION, complete).await?;
        assert_eq!(complete.details["consecutive_passive_waits"], 1);

        let active = classify_tool_start("Bash", &json!({"command": "cargo check"}), now);
        assert!(!is_stagnant(Some(&active), None, 600.0, |_| 900.0));
        assert!(!is_stagnant(Some(&started), None, 600.0, |at| {
            assert_eq!(at, boundary);
            600.0
        }));
        assert!(is_stagnant(Some(&started), None, 600.0, |_| 601.0));
        assert!(!is_stagnant(Some(&started), Some(now), 600.0, |at| {
            assert_eq!(at, now);
            0.0
        }));

        let history = recent_events(&pool, SESSION, 20).await?;
        assert_eq!(history.len(), 3);
        assert_eq!(history[0], complete);
        assert_eq!(history[1], started);
        assert_eq!(history[2].kind, ProgressKind::TestPassed);

        assert_eq!(prune_older_than(&pool, boundary).await?, 1);
        assert_eq!(prune_older_than(&pool, boundary).await?, 0);
        assert_eq!(
            recent_events(&pool, SESSION, 20).await?,
            [complete, started]
        );
        Ok(())
    })
}
