use gobby_agents::completion_wait::CompletionWaiter;
use gobby_core::route_family::BoxFut;
use gobby_daemon::feedback_reviewer::{
    BeforeDispatch, FeedbackLaunch, NativeFeedbackReviewer, ReviewerConfig, ReviewerSpawn,
    SpawnRefusal,
};
use gobby_obs::feedback::{FeedbackReadScope, ReviewerIdentity};
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use std::sync::atomic::AtomicBool;

use super::*;

const DEFINITION: &str = "synthetic-findings-seat";
const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const SYNTHESIS: &str = "# Synthetic daily synthesis";

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Refused,
    RunFailed,
    TimedOut,
    NoSubmission,
    InvalidSubmission,
    Submitted,
    SubmittedThenFailed,
    WrongChild,
    LostLease,
    ReplacedLease,
}

struct Spawn<'a> {
    fixture: &'a Fixture,
    service: &'a FeedbackReviewService,
    outcome: Outcome,
    attempted_assignment: AtomicBool,
    dispatched: AtomicUsize,
}

impl Spawn<'_> {
    async fn launch_checked(
        &self,
        request: FeedbackLaunch<'_>,
        assign: &dyn BeforeDispatch,
    ) -> Result<Uuid> {
        assert_eq!(request.definition, DEFINITION);
        assert_eq!(request.project_id, Uuid::parse_str(PROJECT)?);
        assert_eq!(request.timeout, Duration::from_secs(2));
        assert!(request.prompt.contains("Synthetic reviewer prompt"));
        assert!(!request.prompt.contains("synthetic evidence 1"));
        let report = self.fixture.report_path(false);
        assert!(
            request
                .prompt
                .contains(report.to_str().context("report path")?)
        );

        let agent_run_id = Uuid::parse_str(REVIEWER)?;
        let child_id = Uuid::parse_str(if matches!(self.outcome, Outcome::WrongChild) {
            OTHER_SESSION
        } else {
            SESSION
        })?;
        match self.outcome {
            Outcome::LostLease => self.fixture.pool.revoke_fence(),
            Outcome::ReplacedLease => {
                self.fixture
                    .client
                    .execute(
                        "UPDATE deployment_runtime SET deployment_token = 'successor', fencing_epoch = 2",
                        &[],
                    )
                    .await?;
                self.fixture
                    .pool
                    .rebind_fence(WriteFence::new("successor", 2));
            }
            _ => {}
        }
        self.attempted_assignment.store(true, Ordering::Relaxed);
        assign.before_dispatch(agent_run_id, child_id).await?;
        self.dispatched.fetch_add(1, Ordering::SeqCst);

        let identity = ReviewerIdentity {
            session_id: Uuid::parse_str(SESSION)?,
            agent_run_id,
            project_id: Uuid::parse_str(PROJECT)?,
            machine_id: Uuid::parse_str(MACHINE)?,
        };
        let scope = FeedbackReadScope::Assigned(identity);
        let batch = self
            .service
            .visible_observations_page(scope, RUN, 0, 20)
            .await?;
        let ids: Vec<&str> = batch["observations"]
            .as_array()
            .context("review observations")?
            .iter()
            .map(|item| item["id"].as_str().context("observation ID"))
            .collect::<Result<_>>()?;
        assert_eq!(ids, [FIRST, SECOND]);
        assert!(self.service.visible_run(scope, RETRY).await?.is_none());

        if matches!(
            self.outcome,
            Outcome::Submitted | Outcome::SubmittedThenFailed
        ) {
            self.service
                .submit_assigned_review(RUN, identity, findings()?, SYNTHESIS)
                .await?;
        } else if matches!(self.outcome, Outcome::InvalidSubmission) {
            self.fixture
                .client
                .execute(
                    "UPDATE feedback_review_runs SET findings = '{}'::jsonb, digest_md = $2 WHERE id = $1",
                    &[&RUN, &SYNTHESIS],
                )
                .await?;
        }

        let (status, error) = match self.outcome {
            Outcome::RunFailed | Outcome::SubmittedThenFailed => ("error", Some("synthetic exit")),
            Outcome::TimedOut => ("timeout", None),
            _ => ("success", None),
        };
        self.fixture
            .client
            .execute(
                "UPDATE agent_runs SET status = $2, started_at = now(), completed_at = now(), error = $3
                 WHERE id = $1",
                &[&agent_run_id, &status, &error],
            )
            .await?;
        Ok(agent_run_id)
    }
}

impl ReviewerSpawn for Spawn<'_> {
    fn launch<'a>(
        &'a self,
        request: FeedbackLaunch<'a>,
        assign: &'a dyn BeforeDispatch,
    ) -> BoxFut<'a, Result<Uuid, SpawnRefusal>> {
        Box::pin(async move {
            if matches!(self.outcome, Outcome::Refused) {
                return Err(SpawnRefusal::new("synthetic launch refusal"));
            }
            self.launch_checked(request, assign)
                .await
                .map_err(|error| SpawnRefusal::new(error.to_string()))
        })
    }
}

async fn definition(fixture: &Fixture, row_enabled: bool, body_enabled: bool) -> Result<()> {
    let body = json!({
        "name": DEFINITION,
        "surfaces": ["spawn"],
        "provider": "claude",
        "model": "synthetic-model",
        "enabled": body_enabled,
        "prompts": {"agent": "Synthetic findings reviewer."},
        "workflows": {"rule_selectors": {}},
    });
    let body = AgentDefinitionBody::validate(body, InputMode::IgnoreExtras)
        .map_err(|issues| anyhow::anyhow!("invalid reviewer test definition: {issues:?}"))?;
    fixture.client.execute(
        "INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
         VALUES ($1, $2, $3, $4, $5, 'custom')
         ON CONFLICT (id) DO UPDATE SET enabled = EXCLUDED.enabled, definition_json = EXCLUDED.definition_json",
        &[&Uuid::from_u128(19581), &DEFINITION, &Uuid::parse_str(PROJECT)?, &row_enabled, body.normalized()],
    ).await?;
    Ok(())
}

fn reviewer<'a>(
    spawn: &'a Spawn<'_>,
    definition: Option<&str>,
) -> Result<NativeFeedbackReviewer<'a>> {
    Ok(NativeFeedbackReviewer::new(
        &spawn.fixture.pool,
        spawn.service,
        Arc::new(CompletionWaiter::default()),
        ReviewerConfig {
            project_id: Uuid::parse_str(PROJECT)?,
            definition: definition.map(str::to_owned),
        },
        spawn,
    ))
}

async fn review(reviewer: &impl Reviewer) -> Result<ReviewerResult, ReviewerError> {
    reviewer
        .review("Synthetic reviewer prompt", RUN, Duration::from_secs(2))
        .await
}

#[tokio::test]
async fn native_reviewer_requires_the_configured_enabled_definition() -> Result<()> {
    let fixture = Fixture::open()
        .await?
        .context("isolated feedback hub required")?;
    let service = fixture.service();
    service.freeze_batch(RUN, false, started_at()).await?;
    let spawn = Spawn {
        fixture: &fixture,
        service: &service,
        outcome: Outcome::Submitted,
        attempted_assignment: AtomicBool::new(false),
        dispatched: AtomicUsize::new(0),
    };

    for (configured, enabled, body_enabled, expected) in [
        (
            None,
            false,
            false,
            "configure session_feedback.review.agent",
        ),
        (Some("synthetic-missing-seat"), true, true, "not found"),
        (Some(DEFINITION), false, true, "disabled"),
        (Some(DEFINITION), true, false, "disabled"),
    ] {
        definition(&fixture, enabled, body_enabled).await?;
        let result = review(&reviewer(&spawn, configured)?).await;
        assert!(
            matches!(result, Err(ref error) if error.to_string().contains(expected)),
            "expected {expected:?} for {configured:?}, row enabled={enabled}, body enabled={body_enabled}. Error: {:?}",
            result.as_ref().err()
        );
        assert!(!spawn.attempted_assignment.load(Ordering::Relaxed));
        assert_eq!(spawn.dispatched.load(Ordering::SeqCst), 0);
        assert!(fixture.rows(RUN).await?["run"]["actions"]["reviewer_agent_run_id"].is_null());
    }
    Ok(())
}

#[tokio::test]
async fn native_reviewer_distinguishes_launch_run_timeout_and_report_failures() -> Result<()> {
    for (outcome, expected, dispatched) in [
        (
            Outcome::Refused,
            "launch failed: synthetic launch refusal",
            0,
        ),
        (Outcome::RunFailed, "failed: synthetic exit", 1),
        (Outcome::TimedOut, "timed out", 1),
        (Outcome::NoSubmission, "did not submit its review report", 1),
        (Outcome::InvalidSubmission, "invalid", 1),
    ] {
        let fixture = Fixture::open()
            .await?
            .context("isolated feedback hub required")?;
        let service = fixture.service();
        service.freeze_batch(RUN, false, started_at()).await?;
        fixture.seed_reviewer().await?;
        definition(&fixture, true, true).await?;
        let spawn = Spawn {
            fixture: &fixture,
            service: &service,
            outcome,
            attempted_assignment: AtomicBool::new(false),
            dispatched: AtomicUsize::new(0),
        };
        let result = review(&reviewer(&spawn, Some(DEFINITION))?).await;
        assert!(
            matches!(result, Err(ref error) if error.to_string().contains(expected)),
            "expected {expected:?} for {outcome:?}. Error: {:?}",
            result.as_ref().err()
        );
        assert_eq!(spawn.dispatched.load(Ordering::SeqCst), dispatched);
        assert_eq!(service.backlog_count().await?, 2);
    }
    Ok(())
}

#[tokio::test]
async fn native_reviewer_assigns_before_dispatch_and_prefers_the_durable_submission() -> Result<()>
{
    for outcome in [Outcome::Submitted, Outcome::SubmittedThenFailed] {
        let fixture = Fixture::open()
            .await?
            .context("isolated feedback hub required")?;
        let service = fixture.service();
        service.freeze_batch(RUN, false, started_at()).await?;
        fixture.seed_reviewer().await?;
        definition(&fixture, true, true).await?;
        fixture.client.execute(
            "INSERT INTO feedback_review_runs (id, status, rows_considered, observations, actions)
             VALUES ($1, 'running', 1, $2, $3)",
            &[&RETRY, &json!([{"id": "another-run"}]), &json!({"reviewer_agent_run_id": Uuid::from_u128(19582)})],
        ).await?;
        assert!(service.get_run(RETRY).await?.is_some());
        let spawn = Spawn {
            fixture: &fixture,
            service: &service,
            outcome,
            attempted_assignment: AtomicBool::new(false),
            dispatched: AtomicUsize::new(0),
        };
        let result = review(&reviewer(&spawn, Some(DEFINITION))?).await;
        assert!(
            result.is_ok(),
            "expected durable submission for {outcome:?}. Error: {:?}",
            result.as_ref().err()
        );
        let answer = result?;
        assert_eq!(spawn.dispatched.load(Ordering::SeqCst), 1);
        assert_eq!(answer.agent_run_id, Some(Uuid::parse_str(REVIEWER)?));
        assert_eq!(answer.findings, findings()?);
        assert_eq!(answer.summary_md.as_deref(), Some(SYNTHESIS));
    }
    Ok(())
}

#[tokio::test]
async fn native_reviewer_refuses_an_assignment_to_the_wrong_child() -> Result<()> {
    assert!(lease_valid_after_assignment_refusal(Outcome::WrongChild).await?);
    Ok(())
}

#[tokio::test]
async fn native_reviewer_refuses_dispatch_after_assignment_lease_loss() -> Result<()> {
    assert!(!lease_valid_after_assignment_refusal(Outcome::LostLease).await?);
    Ok(())
}

#[tokio::test]
async fn native_reviewer_refuses_dispatch_after_assignment_lease_replacement() -> Result<()> {
    assert!(!lease_valid_after_assignment_refusal(Outcome::ReplacedLease).await?);
    Ok(())
}

async fn lease_valid_after_assignment_refusal(outcome: Outcome) -> Result<bool> {
    let fixture = Fixture::open()
        .await?
        .context("isolated feedback hub required")?;
    let service = fixture.service();
    service.freeze_batch(RUN, false, started_at()).await?;
    fixture.seed_reviewer().await?;
    definition(&fixture, true, true).await?;
    let captured = fixture.pool.capture_fence();
    let before = fixture.rows(RUN).await?;
    let spawn = Spawn {
        fixture: &fixture,
        service: &service,
        outcome,
        attempted_assignment: AtomicBool::new(false),
        dispatched: AtomicUsize::new(0),
    };
    let result = review(&reviewer(&spawn, Some(DEFINITION))?).await;
    assert!(
        spawn.attempted_assignment.load(Ordering::Relaxed),
        "the spawn must reach the assignment callback for {outcome:?}. Error: {:?}",
        result.as_ref().err()
    );
    assert!(result.is_err());
    assert_eq!(spawn.dispatched.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.rows(RUN).await?, before);
    assert!(!fixture.report_path(false).exists());
    Ok(captured.write_fence_for(&fixture.pool).is_ok())
}
