mod support;

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use gobby_sessions::progress::hook_tools::{record_tool_completion, record_tool_start};
use gobby_sessions::progress::{
    ProgressKind, classify_tool_call, classify_tool_start, is_stagnant, prune_older_than,
    recent_events, record_event,
};
use serde_json::json;
use support::{SESSION, with_session};
use uuid::Uuid;

#[test]
fn hook_progress_records_start_and_completion_for_the_admitted_session() -> Result<()> {
    with_session("active", async |pool| {
        let data = json!({"session_id": Uuid::nil(), "tool_output": "done"});

        record_tool_start(Some(&pool), SESSION, "Read", &data, None).await;
        record_tool_completion(Some(&pool), SESSION, "Read", &data, None).await?;

        let history = recent_events(&pool, SESSION, 10).await?;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].kind, ProgressKind::FileRead);
        let expected_start = classify_tool_start("Read", &json!({}), history[1].recorded_at);
        assert_eq!(history[1], expected_start);
        assert!(recent_events(&pool, Uuid::nil(), 10).await?.is_empty());
        Ok(())
    })
}

#[test]
fn hook_progress_uses_the_first_truthy_output_and_defaults_to_null() -> Result<()> {
    with_session("active", async |pool| {
        let cases = [
            (
                json!({"tool_output": "1 passed", "tool_response": "1 failed"}),
                ProgressKind::TestPassed,
            ),
            (
                json!({"tool_output": "", "tool_response": "1 failed", "tool_result": "1 passed"}),
                ProgressKind::TestFailed,
            ),
            (
                json!({"tool_output": {}, "tool_response": false, "tool_result": "1 passed"}),
                ProgressKind::TestPassed,
            ),
            (json!({}), ProgressKind::ToolCall),
        ];
        for (index, (mut data, expected)) in cases.into_iter().enumerate() {
            data["tool_input"] =
                json!({"command": "uv run pytest tests/worker/test_worker_ops.py"});
            record_tool_completion(Some(&pool), SESSION, "Bash", &data, None).await?;

            let history = recent_events(&pool, SESSION, 10).await?;
            assert_eq!(history.len(), index + 1);
            assert_eq!(history[0].kind, expected, "output case {index}");
        }
        Ok(())
    })
}

#[test]
fn hook_progress_skips_missing_tracker_and_continues_after_write_failures() -> Result<()> {
    with_session("active", async |pool| {
        let data = json!({});
        record_tool_start(None, SESSION, "Read", &data, None).await;
        record_tool_completion(None, SESSION, "Read", &data, None).await?;
        record_tool_start(Some(&pool), Uuid::nil(), "Read", &data, None).await;
        let lost = record_tool_completion(Some(&pool), Uuid::nil(), "Read", &data, None).await;
        assert!(lost.is_err(), "a lost completion was not reported");

        assert!(recent_events(&pool, SESSION, 10).await?.is_empty());
        assert!(recent_events(&pool, Uuid::nil(), 10).await?.is_empty());

        record_tool_start(Some(&pool), SESSION, "Read", &data, None).await;
        let history = recent_events(&pool, SESSION, 10).await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].kind, ProgressKind::ToolStarted);
        Ok(())
    })
}

#[test]
fn shell_progress_keeps_comment_words_like_python() {
    let kinds = [
        ("echo x # git commit", "done"),
        ("make check # pytest", "1 passed"),
        ("git commit -m 'unclosed", "done"),
        ("git commit -m 'fix #1'", "done"),
    ]
    .map(|(command, result)| {
        let arguments = json!({ "command": command });
        classify_tool_call("Bash", &arguments, &json!(result), Utc::now()).kind
    });
    assert_eq!(
        kinds,
        [
            ProgressKind::CommitCreated,
            ProgressKind::TestPassed,
            ProgressKind::CommitCreated,
            ProgressKind::CommitCreated,
        ]
    );
}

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
        record_event(&pool, SESSION, None, old).await?;

        let wait = json!({"tool_name": "wait_for_agent"});
        let started = classify_tool_start("mcp__gobby__call_tool", &wait, boundary);
        assert_eq!(started.kind, ProgressKind::ToolStarted);
        assert_eq!(started.details["effective_tool_name"], "wait_for_agent");
        assert_eq!(started.details["is_passive_wait"], true);
        let started = record_event(&pool, SESSION, None, started).await?;
        assert_eq!(started.details["consecutive_passive_waits"], 0);
        let complete = classify_tool_call(
            "mcp__gobby__call_tool",
            &wait,
            &json!({"outcome": "replied"}),
            now,
        );
        let complete = record_event(&pool, SESSION, None, complete).await?;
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
