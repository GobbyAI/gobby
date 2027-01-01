//! Task admission and claim settlement against the migrated task-state triggers.

use super::*;

#[derive(Clone, Copy)]
enum State {
    Open,
    InProgress,
    NeedsHuman,
    AwaitingReview,
    Deferred,
    Closed,
    EscalatedAt,
    EscalatedFlag,
}

impl State {
    fn bucket(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::InProgress => "in_progress",
            Self::NeedsHuman | Self::AwaitingReview => "needs_human",
            Self::Deferred => "deferred",
            Self::Closed => "closed",
            Self::EscalatedAt | Self::EscalatedFlag => "escalated",
        }
    }

    async fn persist(self, pool: &Pool) -> Result<()> {
        let owner = matches!(self, Self::InProgress).then_some(PARENT);
        let closed = matches!(self, Self::Closed);
        let escalated_at = matches!(self, Self::EscalatedAt);
        let escalated_flag = matches!(self, Self::EscalatedFlag);
        let hold = match self {
            Self::NeedsHuman => Some("needs_human"),
            Self::Deferred => Some("deferred"),
            _ => None,
        };
        let labels = if matches!(self, Self::AwaitingReview) {
            json!(["awaiting-human-review"])
        } else {
            json!([])
        };
        let db = pool.get().await?;
        db.execute(
            "UPDATE tasks SET claimed_by_session_id = $2::text::uuid,
                closed_at = CASE WHEN $3 THEN now() END,
                closed_reason = CASE WHEN $3 THEN 'done' END,
                escalated_at = CASE WHEN $4 THEN now() END,
                is_escalated = $5,
                hold_state = $6,
                follow_up_at = CASE WHEN $6 = 'deferred' THEN now() + INTERVAL '1 day' END,
                labels = $7,
                validation_criteria = 'Verify the synthetic launch.'
             WHERE id = $1::text::uuid",
            &[
                &TASK,
                &owner,
                &closed,
                &escalated_at,
                &escalated_flag,
                &hold,
                &labels,
            ],
        )
        .await?;
        let bucket: String = db
            .query_one(
                "SELECT state_bucket FROM tasks WHERE id = $1::text::uuid",
                &[&TASK],
            )
            .await?
            .get(0);
        assert_eq!(bucket, self.bucket());
        Ok(())
    }
}

async fn spawn_task(registry: &ToolRegistry) -> Result<Value> {
    let mut args = spawn_arguments();
    args["task_id"] = json!(TASK);
    call(registry, PARENT, args).await
}

async fn settled_claim(
    pool: &Pool,
    run: Uuid,
) -> Result<(Option<Uuid>, Option<Uuid>, String, i64)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT t.claimed_by_session_id, r.claimed_session_id, t.state_bucket,
                (SELECT count(*) FROM task_dispatch_mutex WHERE run_id = r.id)
         FROM tasks t CROSS JOIN agent_runs r WHERE t.id = $1::text::uuid AND r.id = $2",
            &[&TASK, &run],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2), row.get(3)))
}

async fn task_hold(pool: &Pool) -> Result<Value> {
    Ok(pool.get().await?.query_one(
        "SELECT jsonb_build_array(hold_state, follow_up_at, labels) FROM tasks WHERE id = $1::text::uuid",
        &[&TASK],
    ).await?.get(0))
}

#[derive(Debug, PartialEq, Eq)]
struct ClaimOutcome {
    task_is_claimed_by_child: bool,
    run_is_claimed_by_child: bool,
    bucket: String,
    reservations: i64,
    dispatches: usize,
}

fn claim_outcome(state: State) -> Result<ClaimOutcome> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        state.persist(pool).await?;
        let hold = task_hold(pool).await?;
        let answer = spawn_task(registry).await?;
        assert_eq!(answer["success"], true, "{}: {answer}", state.bucket());
        let run = read_id(&answer, "run_id");
        let child = read_id(&answer, "child_session_id");
        wait_for_status(pool, run, "running").await?;
        assert_eq!(task_hold(pool).await?, hold);
        let (task_owner, run_owner, bucket, reservations) = settled_claim(pool, run).await?;
        Ok(ClaimOutcome {
            task_is_claimed_by_child: task_owner == Some(child),
            run_is_claimed_by_child: run_owner == Some(child),
            bucket,
            reservations,
            dispatches: io.hub.load(Ordering::SeqCst),
        })
    })
}

fn refused_spawn(state: State) -> Result<Value> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        state.persist(pool).await?;
        let before = launch_rows(pool).await?;
        let answer = spawn_task(registry).await?;
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        assert_eq!(io.node.load(Ordering::SeqCst), 0);
        Ok(answer)
    })
}

fn claim_after_transition(state: State) -> Result<(Option<Uuid>, Option<Uuid>, String, i64)> {
    let launch = Arc::new(Pause::default());
    fixture(
        FakeIo {
            launch_pause: Some(Arc::clone(&launch)),
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            State::InProgress.persist(pool).await?;
            let answer = spawn_task(registry).await?;
            assert_eq!(answer["success"], true);
            let run = read_id(&answer, "run_id");
            let child = read_id(&answer, "child_session_id");
            tokio::time::timeout(Duration::from_secs(3), launch.entered.notified()).await?;
            assert_eq!(settled_claim(pool, run).await?.1, Some(child));
            state.persist(pool).await?;
            launch.release.notify_one();
            wait_for_status(pool, run, "running").await?;
            let row = pool
                .get()
                .await?
                .query_one(
                    "SELECT metadata_json, EXISTS (
                    SELECT 1 FROM session_tasks WHERE session_id = $1 AND task_id = $2::text::uuid
                        AND action IN ('claimed', 'claim_handed')
                 )
                 FROM inter_session_messages WHERE from_session = $1 AND to_session = $3::text::uuid
                    AND message_type = 'agent_started'",
                    &[&child, &TASK, &PARENT],
                )
                .await?;
            let receipt: Value = row.get(0);
            assert_eq!(
                receipt,
                json!({"run_id": run, "child_session_id": child, "claim": true})
            );
            assert!(!row.get::<_, bool>(1), "the child has no claim link");
            assert_eq!(io.hub.load(Ordering::SeqCst), 1);
            settled_claim(pool, run).await
        },
    )
}

fn transferred(bucket: &str) -> ClaimOutcome {
    ClaimOutcome {
        task_is_claimed_by_child: true,
        run_is_claimed_by_child: true,
        bucket: bucket.into(),
        reservations: 1,
        dispatches: 1,
    }
}

fn refusal() -> Value {
    json!({"success": false, "skipped": true, "task_id": TASK,
        "error": "Task #1 is not actionable; refusing to spawn agent"})
}

#[test]
fn open_unclaimed_task_is_admitted_and_claimed() -> Result<()> {
    assert_eq!(claim_outcome(State::Open)?, transferred("in_progress"));
    Ok(())
}

#[test]
fn in_progress_task_keeps_the_authorized_claim_transfer() -> Result<()> {
    assert_eq!(
        claim_outcome(State::InProgress)?,
        transferred("in_progress")
    );
    Ok(())
}

#[test]
fn needs_human_task_is_admitted_and_claimed() -> Result<()> {
    assert_eq!(
        claim_outcome(State::NeedsHuman)?,
        transferred("needs_human")
    );
    Ok(())
}

#[test]
fn awaiting_human_review_task_is_admitted_and_claimed() -> Result<()> {
    assert_eq!(
        claim_outcome(State::AwaitingReview)?,
        transferred("needs_human")
    );
    Ok(())
}

#[test]
fn deferred_task_is_admitted_and_claimed() -> Result<()> {
    assert_eq!(claim_outcome(State::Deferred)?, transferred("deferred"));
    Ok(())
}

#[test]
fn closed_task_is_refused_before_effects() -> Result<()> {
    assert_eq!(refused_spawn(State::Closed)?, refusal());
    Ok(())
}

#[test]
fn task_with_escalation_timestamp_is_refused_before_effects() -> Result<()> {
    assert_eq!(refused_spawn(State::EscalatedAt)?, refusal());
    Ok(())
}

#[test]
fn task_with_escalation_flag_is_refused_before_effects() -> Result<()> {
    assert_eq!(refused_spawn(State::EscalatedFlag)?, refusal());
    Ok(())
}

#[test]
fn task_closed_after_admission_keeps_no_child_claim() -> Result<()> {
    assert_eq!(
        claim_after_transition(State::Closed)?,
        (None, None, "closed".into(), 1)
    );
    Ok(())
}

#[test]
fn task_escalated_after_admission_keeps_no_child_claim() -> Result<()> {
    assert_eq!(
        claim_after_transition(State::EscalatedAt)?,
        (None, None, "escalated".into(), 1)
    );
    Ok(())
}
