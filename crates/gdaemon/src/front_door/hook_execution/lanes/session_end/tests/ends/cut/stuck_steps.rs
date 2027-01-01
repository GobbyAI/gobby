//! Python monitor behavior, with stored progress and a scripted terminal.

use chrono::Utc;
use gobby_agents::coordination_wait::{CoordinationWaits, WaitCondition, WaitRequest};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::progress::{ProgressEvent, ProgressKind, record_event};
use gobby_terminals::composer_ledger::{
    ComposerLedger, ComposerRead, EditSummary, HostEvent, InputEffect,
};

use super::*;
use crate::periodic::stuck_steps::{autonomous_stuck_agents, provider_stalls};
use crate::periodic::unhealthy_agents::SweepHost;
use crate::wake_host::NativeComposerLedger;

#[path = "stuck_ending_effects.rs"]
mod ending_effects;

const PROVIDER_ERROR: &str = "fixture-provider-stall\n";

async fn install_stalled_input_rule(fixture: &Fixture) -> anyhow::Result<()> {
    fixture
        .sql(
            "UPDATE detection_manifests SET content = content || $rule$
[[rules]]
id = 'stalled_input'
state = 'idle'
priority = 10
region = 'whole_recent'
contains = ['fixture-draft']
$rule$ WHERE provider_id = 'fixture'",
        )
        .await
}

async fn install_provider_rule(fixture: &Fixture) -> anyhow::Result<()> {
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
        .await
}

async fn record_loop(fixture: &Fixture, passive: bool) -> anyhow::Result<()> {
    for _ in 0..5 {
        record_event(
            &fixture.pool,
            uuid(SESSION),
            None,
            ProgressEvent {
                kind: ProgressKind::ToolCall,
                tool_name: Some("fixture_search".into()),
                details: json!({"is_passive_wait": passive}),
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
    record_loop(fixture, false).await?;
    Ok(rig)
}

/// A5: a passive tool loop with a stored agent subscription stays quiet.
#[test]
fn a_passive_loop_waits_for_its_subscribed_run() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = stuck_fixture(&fixture).await?;
        record_loop(&fixture, true).await?;
        fixture
            .sql(&format!(
                "INSERT INTO completion_subscribers (completion_id, session_id)
                 VALUES ('{OTHER_RUN}', '{SESSION}')"
            ))
            .await?;
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;
        assert_eq!(pass(&step).await?, Some(0));
        assert!(rig.typed().is_empty());

        fixture
            .sql(&format!(
                "DELETE FROM completion_subscribers WHERE completion_id = '{OTHER_RUN}'
                 AND session_id = '{SESSION}'"
            ))
            .await?;
        assert_eq!(pass(&step).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        Ok(())
    })
}

async fn pass(step: &Arc<dyn NativeStep>) -> anyhow::Result<Option<u64>> {
    let (_stop, receiver) = watch::channel(false);
    let outcome = step.run(NativeStop(receiver)).await;
    anyhow::ensure!(outcome.ok, "monitor pass failed: {:?}", outcome.error);
    Ok(outcome.count)
}

/// A2/A3: standing seats and coordinated waits do not consume an intervention.
#[test]
fn a_standing_seat_and_a_coordinated_wait_keep_their_run() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = stuck_fixture(&fixture).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET resume_metadata_json =
                     COALESCE(resume_metadata_json, '{{}}'::jsonb) ||
                     '{{\"execution_mode\":\"interactive\"}}'::jsonb WHERE id = '{RUN}'"
            ))
            .await?;
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;
        assert_eq!(pass(&step).await?, Some(0));
        assert!(rig.typed().is_empty());
        assert_eq!(held(&fixture, RUN).await?["status"], "running");

        fixture
            .sql(&format!(
                "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json -
                     'execution_mode' WHERE id = '{RUN}'"
            ))
            .await?;
        let waits = CoordinationWaits(&fixture.pool);
        let waiting = waits
            .register(WaitRequest {
                waiter: uuid(SESSION),
                owner: uuid(OTHER),
                condition: WaitCondition::Reply,
                timeout_seconds: 300.0,
            })
            .await?;
        assert_eq!(pass(&step).await?, Some(0));
        assert!(rig.typed().is_empty());
        assert_eq!(held(&fixture, RUN).await?["status"], "running");

        waits.cancel(&waiting.id, uuid(SESSION)).await?;
        assert_eq!(pass(&step).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        Ok(())
    })
}

/// A11: observe a real ledger draft, then clear it without changing the tool-loop verdict.
#[test]
fn a_draft_blocks_stuck_enter_and_keeps_the_fingerprint() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = stuck_fixture(&fixture).await?;
        let ledger = rig.extensions.get::<NativeComposerLedger>().unwrap();
        ledger.0.lock().await.observe_host_event(
            "fixture-epoch",
            1,
            HostEvent::Input {
                terminal_id: PANE,
                effect: InputEffect::Edit,
                interrupt: false,
                submit: None,
                edits: EditSummary::Absent,
            },
            None,
            1.0,
        );
        assert!(matches!(
            ledger.0.lock().await.read(PANE),
            ComposerRead::Draft { .. }
        ));
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;
        assert_eq!(pass(&step).await?, Some(1));
        assert!(rig.typed().is_empty());

        ledger.0.lock().await.record_spawn(PANE, "fixture-epoch");
        assert_eq!(pass(&step).await?, Some(0));
        assert!(rig.typed().is_empty());
        Ok(())
    })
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
        install_stalled_input_rule(&fixture).await?;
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
        let rig = Rig::new(&fixture, PROVIDER_ERROR).await?;
        install_provider_rule(&fixture).await?;
        let step = build(&fixture, rig.extensions.clone(), provider_stalls)?;

        assert_eq!(pass(&step).await?, Some(0));
        assert_eq!(rig.reads(), read("text", 8));
        assert!(rig.typed().is_empty());
        assert_eq!(held(&fixture, RUN).await?["status"], "running");
        Ok(())
    })
}
