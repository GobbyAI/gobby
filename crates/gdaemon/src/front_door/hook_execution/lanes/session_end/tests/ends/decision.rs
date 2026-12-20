//! B2 rows for the end decision: the lane's end services settle one run from its rows, its
//! transcript, its step workflow and its terminals. Every row fails on the unbound end services.

use std::os::unix::fs::PermissionsExt;

use gobby_agents::session_end_decision::{SessionEndAction, SessionEndDecision};

use super::*;
use crate::hook_handlers::composer::end_ports::EndDecision;

async fn settle(fixture: &Fixture, turns: Option<u32>) -> anyhow::Result<EndDecision> {
    let owner = WakeBinding {
        session: uuid(SESSION),
        scope: scope(),
        source: "claude",
        external_id: "end-lane-live",
    };
    fixture
        .lanes
        .end_services()
        .decision(owner, uuid(RUN), turns)
        .await
        .map_err(|error| anyhow::anyhow!("the run was not decided: {error:?}"))
}

async fn decided(fixture: &Fixture, turns: Option<u32>) -> anyhow::Result<SessionEndDecision> {
    Ok(settle(fixture, turns).await?.decision)
}

fn failure(decision: &SessionEndDecision) -> &str {
    match &decision.action {
        SessionEndAction::Fail { reason } => reason,
        SessionEndAction::Complete => "completed",
    }
}

async fn seed_activity(fixture: &Fixture) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "UPDATE sessions SET tool_call_count = 3, turn_count = 2, summary_markdown = 'done'
             WHERE id = '{SESSION}'"
        ))
        .await
}

async fn seed_step(fixture: &Fixture, snapshot: &str) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "INSERT INTO agent_step_instances
                 (id, session_id, agent_name, current_step, snapshot_json)
             VALUES (gen_random_uuid(), '{SESSION}', 'end-lane-fixture', 'polish',
                 '{snapshot}'::jsonb)"
        ))
        .await
}

#[test]
fn a_run_with_activity_completes_with_its_result_and_counts() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        seed_activity(&fixture).await?;
        assert_eq!(
            decided(&fixture, Some(5)).await?,
            SessionEndDecision {
                action: SessionEndAction::Complete,
                result: "done".into(),
                tool_calls_count: 3,
                turns_used: 5,
            }
        );
        Ok(())
    })
}

/// The rows hold no counts, so only the transcript shows the agent worked.
#[test]
fn a_live_transcript_supplies_the_counts_the_rows_lack() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        append(
            &fixture.homes.transcript,
            &record("assistant", "answer", "All done"),
        )?;
        let decision = decided(&fixture, None).await?;
        assert_eq!(decision.action, SessionEndAction::Complete);
        assert_eq!(decision.turns_used, 1);
        Ok(())
    })
}

/// As in Python, the other counts decide when the transcript cannot be read: no activity is a
/// failure, never a completion and never a run left open.
#[test]
fn an_unreadable_transcript_leaves_the_decision_to_the_rows() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        append(
            &fixture.homes.transcript,
            &record("assistant", "answer", "All done"),
        )?;
        std::fs::set_permissions(
            &fixture.homes.transcript,
            std::fs::Permissions::from_mode(0o000),
        )?;
        let idle = decided(&fixture, None).await?;
        assert!(
            failure(&idle).starts_with("Agent completed with no activity"),
            "{idle:?}"
        );
        seed_activity(&fixture).await?;
        let active = decided(&fixture, None).await?;
        assert_eq!(active.action, SessionEndAction::Complete);
        Ok(())
    })
}

#[test]
fn an_unfinished_step_workflow_fails_the_run_unless_its_task_is_closed() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        seed_activity(&fixture).await?;
        seed_step(
            &fixture,
            r#"{"steps": [{"name": "polish"}], "exit_condition": "vars.finished"}"#,
        )
        .await?;
        fixture.seed_variables(json!({"finished": false})).await?;
        let unfinished = decided(&fixture, None).await?;
        assert!(
            failure(&unfinished).contains("current_step=polish; exit_condition=vars.finished"),
            "{unfinished:?}"
        );
        fixture.seed_task(json!([])).await?;
        fixture
            .sql(&format!(
                "UPDATE tasks SET closed_at = now() WHERE id = '{TASK}';
                 UPDATE agent_runs SET task_id = '{TASK}' WHERE id = '{RUN}'"
            ))
            .await?;
        let closed = decided(&fixture, None).await?;
        assert_eq!(closed.action, SessionEndAction::Complete);
        assert!(closed.result.contains("Task completion: task=#7"));
        Ok(())
    })
}

/// Python reads a corrupt snapshot as no workflow and completes the run. The port refuses to
/// decide instead, so the run stays open for the next end.
#[test]
fn a_corrupt_step_snapshot_decides_nothing() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        seed_activity(&fixture).await?;
        assert_eq!(
            decided(&fixture, None).await?.action,
            SessionEndAction::Complete,
            "control"
        );
        seed_step(&fixture, r#"{"steps": 7}"#).await?;
        assert!(settle(&fixture, None).await.is_err());
        Ok(())
    })
}

/// The fixture has no worker, so nothing can say whether the terminal's spawn is in doubt.
#[test]
fn an_unknown_terminal_owner_decides_nothing() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        fixture.seed_pane().await?;
        seed_activity(&fixture).await?;
        assert!(settle(&fixture, None).await?.held_terminals.is_empty());
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET terminal_id = '{PANE}' WHERE id = '{RUN}'"
            ))
            .await?;
        assert!(settle(&fixture, None).await.is_err());
        Ok(())
    })
}

#[test]
fn a_run_outside_the_admitted_scope_decides_nothing() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        seed_activity(&fixture).await?;
        settle(&fixture, None).await.context("control")?;
        fixture
            .sql(&format!(
                "UPDATE sessions SET agent_run_id = NULL WHERE id = '{SESSION}'"
            ))
            .await?;
        assert!(settle(&fixture, None).await.is_err());
        Ok(())
    })
}
