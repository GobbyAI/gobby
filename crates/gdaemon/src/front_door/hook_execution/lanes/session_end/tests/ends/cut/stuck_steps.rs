//! Python monitor behavior, with stored progress and a scripted terminal.

use chrono::Utc;
use gobby_sessions::progress::{ProgressEvent, ProgressKind, record_event};
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead};

use super::*;
use crate::periodic::stuck_steps::{autonomous_stuck_agents, provider_stalls};
use crate::wake_host::NativeComposerLedger;

async fn record_loop(fixture: &Fixture) -> anyhow::Result<()> {
    for _ in 0..5 {
        record_event(
            &fixture.pool,
            uuid(SESSION),
            None,
            ProgressEvent {
                kind: ProgressKind::ToolCall,
                tool_name: Some("fixture_search".into()),
                details: json!({}),
                recorded_at: Utc::now(),
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("record fixture progress: {error:?}"))?;
    }
    Ok(())
}

async fn stuck_fixture(fixture: &Fixture) -> anyhow::Result<Rig> {
    let mut rig = Rig::new(fixture, EMPTY_COMPOSER).await?;
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn(PANE, "fixture-epoch");
    assert_eq!(ledger.read(PANE), ComposerRead::Empty);
    rig.extensions
        .insert(NativeComposerLedger(Arc::new(tokio::sync::Mutex::new(
            ledger,
        ))));
    record_loop(fixture).await?;
    Ok(rig)
}

async fn pass(step: &Arc<dyn NativeStep>) -> anyhow::Result<Option<u64>> {
    let (_stop, receiver) = watch::channel(false);
    let outcome = step.run(NativeStop(receiver)).await;
    anyhow::ensure!(outcome.ok, "monitor pass failed: {:?}", outcome.error);
    Ok(outcome.count)
}

/// A6/A11: A definitive pre-write failure is eligible next pass. A delivered Enter is deduplicated.
#[test]
fn stuck_enter_retries_stage_none_then_remembers_the_fingerprint() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = stuck_fixture(&fixture).await?;
        rig.answer_next_writes([refused()]);
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;

        assert_eq!(pass(&step).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        assert_eq!(pass(&step).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        assert_eq!(pass(&step).await?, Some(0));
        assert!(rig.typed().is_empty());
        assert_eq!(held(&fixture, RUN).await?["status"], "running");
        Ok(())
    })
}

/// A11: quarantine returns a value before dispatch, so releasing it leaves the fingerprint set.
#[test]
fn a_quarantined_stuck_enter_keeps_its_fingerprint() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = stuck_fixture(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE terminals SET automatic_write_quarantined_at = now(),
                     automatic_write_quarantine_action_key = 'fixture-other-write'
                 WHERE id = '{PANE}'"
            ))
            .await?;
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;

        assert_eq!(pass(&step).await?, Some(1));
        assert!(rig.typed().is_empty());
        fixture
            .sql(&format!(
                "UPDATE terminals SET automatic_write_quarantined_at = NULL,
                     automatic_write_quarantine_action_key = NULL WHERE id = '{PANE}'"
            ))
            .await?;
        assert_eq!(pass(&step).await?, Some(0));
        assert!(rig.typed().is_empty());

        let restarted = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;
        assert_eq!(pass(&restarted).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        Ok(())
    })
}

/// A7: the first draft observation starts grace. The next pass keeps it after the pane changes.
#[test]
fn a_live_draft_starts_one_grace_window() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, DRAFT).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET started_at = now() - interval '15 minutes'
                 WHERE id = '{RUN}'"
            ))
            .await?;
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;

        assert_eq!(pass(&step).await?, Some(0));
        assert_eq!(rig.reads(), read("text", 15));
        rig.show(PANE, ORDINARY);
        rig.later(1);
        assert_eq!(pass(&step).await?, Some(0));
        assert!(rig.reads().is_empty());
        assert!(rig.typed().is_empty());
        assert_eq!(held(&fixture, RUN).await?["status"], "running");
        Ok(())
    })
}

/// P1/P3: the stall pass reads eight lines and a first matching observation is not a termination.
#[test]
fn provider_stall_observes_an_eight_line_pane_before_acting() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, "fixture-provider-stall\n").await?;
        fixture
            .sql(
                "UPDATE detection_manifests SET content = content || $rule$
[[rules]]
id = 'pane_provider_error'
state = 'idle'
priority = 10
region = 'whole_recent'
contains = ['fixture-provider-stall']
$rule$ WHERE provider_id = 'fixture'",
            )
            .await?;
        let step = build(&fixture, rig.extensions.clone(), provider_stalls)?;

        assert_eq!(pass(&step).await?, Some(0));
        assert_eq!(rig.reads(), read("text", 8));
        assert!(rig.typed().is_empty());
        assert_eq!(held(&fixture, RUN).await?["status"], "running");
        Ok(())
    })
}
