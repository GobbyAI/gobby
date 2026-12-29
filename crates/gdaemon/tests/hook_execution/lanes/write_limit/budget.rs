//! The transactions of one queued hook share one `hooks.adapter_timeout`. Once it is used up,
//! each later one still gets `hooks.blocking_call_reserve`, so a hook held at many steps ends in
//! time and its unblocked steps are still stored.

use super::*;

const RESERVE: Duration = Duration::from_secs(1);
/// What a wait may differ from its limit on a busy machine.
const SLACK: Duration = Duration::from_millis(600);
const STATUS_IDLE: &str = "SELECT status = 'idle' FROM sessions WHERE id::text = $1";

/// One piece of work the scripted rule pass does inside the hook.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// A write to the held audit table.
    Held,
    /// The same write under the caller's own deadline of [`TIGHT`].
    Tight,
    /// A transaction nothing holds up, while every connection of the pool is lent.
    FreeWithoutConnection,
    /// A transaction of one second.
    Slow,
    /// Two seconds without a transaction.
    Paused,
    /// A transaction of one second inside another one.
    Nested,
    /// Two transactions of one second at the same time.
    Parallel,
}

type Done = Result<(), TransactionError>;

async fn run_sql(pool: &Pool, statement: &str) -> Done {
    pool.transaction(None, async |txn| {
        txn.execute(statement, &[]).await.map(|_| ())
    })
    .await
}

const HELD_WRITE: &str = "DELETE FROM workflow_audit_log";
const ONE_SECOND: &str = "SELECT pg_sleep(1)";

async fn act(pool: &Pool, step: Step) -> (Done, Duration) {
    let mut started = Instant::now();
    let done = match step {
        Step::Held => run_sql(pool, HELD_WRITE).await,
        Step::Tight => {
            pool.transaction_until((started + TIGHT).into(), None, async |txn| {
                txn.execute(HELD_WRITE, &[]).await.map(|_| ())
            })
            .await
        }
        Step::FreeWithoutConnection => {
            let lent = (pool.get().await, pool.get().await);
            assert!(lent.0.is_ok() && lent.1.is_ok(), "guard: the pool is lent");
            assert_eq!(pool.status().max_size, 2, "guard: two are the whole pool");
            started = Instant::now();
            run_sql(pool, "SELECT 1").await
        }
        Step::Slow => run_sql(pool, ONE_SECOND).await,
        Step::Paused => {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok(())
        }
        Step::Nested => {
            pool.transaction(None, async |_txn| run_sql(pool, ONE_SECOND).await)
                .await
        }
        Step::Parallel => {
            let (first, second) =
                tokio::join!(run_sql(pool, ONE_SECOND), run_sql(pool, ONE_SECOND));
            first.and(second)
        }
    };
    (done, started.elapsed())
}

/// Whether a step was stored, else its error's class, how long it took, and how long its delivery
/// had run before the first step. The delivery's own transactions in that time count against the
/// same budget.
type Ran = (Result<(), &'static str>, Duration, Duration);
/// The steps of one hook.
type Took = Vec<Ran>;

struct Script {
    pool: Arc<Pool>,
    steps: &'static [Step],
    delivered: OnceLock<Instant>,
    hooks: Mutex<Vec<Took>>,
}

impl Script {
    /// Marks the start of the delivery, right before the door gets it.
    fn deliver(&self) {
        self.delivered.get_or_init(Instant::now);
    }
}

impl RuleDriver for Script {
    fn evaluate<'a>(
        &'a self,
        _: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let before = self.delivered.get().map_or(Duration::MAX, Instant::elapsed);
            let mut took = Took::new();
            for step in self.steps {
                let (done, elapsed) = act(&self.pool, *step).await;
                took.push((done.map_err(|error| error.log_class()), elapsed, before));
            }
            if let Ok(mut hooks) = self.hooks.lock() {
                hooks.push(took);
            }
            allow()
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// A door with [`LIMIT`] and `reserve` whose rule pass runs `steps`.
fn scripted(
    hub: &Hub,
    steps: &'static [Step],
    reserve: Duration,
) -> (Arc<HookExecution>, Arc<Script>) {
    let script = Arc::new(Script {
        pool: Arc::clone(&hub.pool),
        steps,
        delivered: OnceLock::new(),
        hooks: Mutex::default(),
    });
    let mut parts = Parts::with(&script);
    parts.config = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            (
                "hooks.adapter_timeout".to_owned(),
                json!(LIMIT.as_secs_f64()),
            ),
            (
                "hooks.blocking_call_reserve".to_owned(),
                json!(reserve.as_secs_f64()),
            ),
        ])),
    };
    (Arc::new(binding(hub, parts)), script)
}

fn hooks(script: &Script) -> Result<Vec<Took>> {
    let hooks = script.hooks.lock().map_err(|_| anyhow!("the script"))?;
    ensure!(!hooks.is_empty(), "guard: the script did not run");
    Ok(hooks.clone())
}

/// What the steps of one queued hook took while the audit table was held.
fn while_held(steps: &'static [Step], reserve: Duration) -> Result<Took> {
    let claimed = Claimed::new("claude")?;
    let (door, script) = scripted(&claimed.hub, steps, reserve);
    let held = Held::new(&claimed, AUDIT)?;
    // Either answer ends the hook; these rows are about its steps.
    let result = tool_result(&claimed);
    script.deliver();
    let _answer = block_on(ended(&door, &result))?;
    held.release()?;
    hooks(&script)?.pop().context("the hook's steps")
}

/// A held step that ended once `limit`, less what its delivery had used before the first step,
/// was over, with no more than [`SLACK`] between them.
fn ended_at((stored, took, before): Ran, limit: Duration) {
    /// More than this before the first step leaves too little of the budget to measure.
    const MOST: Duration = Duration::from_millis(1500);
    println!("held for {took:?} of {limit:?}, {before:?} after the delivery began");
    assert!(stored.is_err(), "guard: the write was not held");
    assert!(
        before <= MOST,
        "guard: the first step came after {before:?}"
    );
    assert!(
        took + before + SLACK > limit && took < limit + SLACK,
        "ended after {took:?} with {limit:?} left, {before:?} after the delivery began"
    );
}

/// A held step that ended at the minimum every step keeps, whatever came before it.
fn ended_at_the_minimum((stored, took, _): Ran) {
    ended_at((stored, took, Duration::ZERO), RESERVE);
}

/// RED: the second held write waits for a whole limit of its own.
#[test]
fn a_held_step_after_a_used_up_budget_ends_at_the_minimum() -> Result<()> {
    let took = while_held(&[Step::Held, Step::Held], RESERVE)?;
    ended_at(took[0], LIMIT);
    ended_at_the_minimum(took[1]);
    Ok(())
}

/// RED: the held write ignores the second the transaction before it took.
#[test]
fn a_later_step_gets_what_the_earlier_ones_left() -> Result<()> {
    let took = while_held(&[Step::Slow, Step::Held], RESERVE)?;
    ended_at(took[1], LIMIT - Duration::from_secs(1));
    Ok(())
}

/// RED: a transaction inside another one counts once, so two of three seconds are left.
#[test]
fn a_nested_transaction_counts_once() -> Result<()> {
    let took = while_held(&[Step::Nested, Step::Held], RESERVE)?;
    let (stored, _, before) = took[0];
    ensure!(
        stored.is_ok(),
        "guard: the nested transaction failed: {stored:?}, the first step came after {before:?}"
    );
    ended_at(took[1], LIMIT - Duration::from_secs(1));
    Ok(())
}

/// RED: two transactions at the same time count both, so one of three seconds is left. The
/// minimum is smaller here, so the rest shows.
#[test]
fn parallel_transactions_count_both() -> Result<()> {
    let took = while_held(&[Step::Parallel, Step::Held], Duration::from_millis(100))?;
    ensure!(took[0].0.is_ok(), "guard: a parallel transaction failed");
    ended_at(took[1], LIMIT - Duration::from_secs(2));
    Ok(())
}

/// Control: time outside a transaction costs nothing.
#[test]
fn time_outside_a_transaction_costs_nothing() -> Result<()> {
    let took = while_held(&[Step::Paused, Step::Held], RESERVE)?;
    ended_at(took[1], LIMIT);
    Ok(())
}

/// Control: the caller's own tighter deadline wins over the minimum.
#[test]
fn a_tighter_deadline_wins_after_a_used_up_budget() -> Result<()> {
    let took = while_held(&[Step::Held, Step::Tight], RESERVE)?;
    let (stored, tight, _) = took[1];
    ensure!(stored.is_err(), "guard: the write was not held");
    assert!(tight < RESERVE, "the minimum won: {tight:?}");
    Ok(())
}

/// RED: with a reserve of 0 a used-up budget refuses at once, before it asks for a connection,
/// and never sends a limit of 0, which PostgreSQL reads as none.
#[test]
fn without_a_reserve_a_used_up_budget_refuses_before_a_connection() -> Result<()> {
    let took = while_held(&[Step::Held, Step::FreeWithoutConnection], Duration::ZERO)?;
    ended_at(took[0], LIMIT);
    let (stored, refused, _) = took[1];
    assert!(stored.is_err(), "the used-up budget still wrote");
    assert!(refused < SLACK, "it waited for a connection: {refused:?}");
    Ok(())
}

/// RED: two deliveries of one session at the same time have a budget each.
#[test]
fn two_deliveries_of_one_session_do_not_share_a_budget() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let (door, script) = scripted(&claimed.hub, &[Step::Held, Step::Held], RESERVE);
    let result = |call: &str, envelope: &str| {
        let input = claimed.claude("PostToolUse", "Bash", bash("cargo test"), Some(call));
        delivery("post-tool-use", input, envelope)
    };
    let (first, second) = (
        result("call-first", "n-1766200000110-first"),
        result("call-second", "n-1766200000111-second"),
    );
    let held = Held::new(&claimed, AUDIT)?;
    script.deliver();
    block_on(async {
        let (first, second) = tokio::join!(ended(&door, &first), ended(&door, &second));
        // Either answer ends a hook; the row is about their steps.
        let _answers = (first?, second?);
        Ok(())
    })?;
    held.release()?;
    let hooks = hooks(&script)?;
    ensure!(hooks.len() == 2, "guard: both hooks ran their steps");
    for took in hooks {
        ended_at(took[0], LIMIT);
        ended_at_the_minimum(took[1]);
    }
    Ok(())
}

/// Control: the end of a turn is stored although an earlier step used up the budget.
#[test]
fn a_turn_still_ends_after_a_used_up_budget() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let (door, script) = scripted(&claimed.hub, &[Step::Held], RESERVE);
    let stop = delivery(
        "stop",
        json!({
            "session_id": EXTERNAL,
            "cwd": claimed.root,
            "machine_id": HUB,
            "hook_event_name": "Stop",
        }),
        "n-1766200000112-stop",
    );
    let held = Held::new(&claimed, AUDIT)?;
    block_on(async {
        ensure!(
            !holds(&claimed.hub.pool, STATUS_IDLE).await?,
            "guard: the turn is still open"
        );
        script.deliver();
        ended(&door, &stop)
            .await?
            .map_err(|error| anyhow!("the stop was refused: {error:?}"))?;
        assert!(
            holds(&claimed.hub.pool, STATUS_IDLE).await?,
            "the end of the turn was lost"
        );
        Ok(())
    })?;
    held.release()?;
    ended_at(hooks(&script)?[0][0], LIMIT);
    Ok(())
}

/// Control: a scheduled recovery keeps a limit of its own after its hook used up the budget.
#[test]
fn a_scheduled_recovery_keeps_its_own_limit() -> Result<()> {
    /// The third failure is resumed after four seconds.
    const DELAY: Duration = Duration::from_secs(4);
    let claimed = Claimed::new("claude")?;
    let failure = third_failure(&claimed)?;
    let (door, script) = scripted(&claimed.hub, &[Step::Held], RESERVE);
    let audit = Held::new(&claimed, AUDIT)?;
    let took = block_on(async {
        script.deliver();
        ended(&door, &failure)
            .await?
            .map_err(|error| anyhow!("guard: the failed stop was refused: {error:?}"))?;
        let scheduled = Instant::now();
        let messages = Held::new(&claimed, MESSAGES)?;
        becomes_true(&claimed.hub.pool, ATTENTION_RAISED).await?;
        ensure!(
            !holds(&claimed.hub.pool, RESUME_QUEUED).await?,
            "guard: the resume was not held"
        );
        messages.release()?;
        Ok(scheduled.elapsed())
    })?;
    audit.release()?;
    ended_at(hooks(&script)?[0][0], LIMIT);
    assert!(
        took + SLACK > DELAY + LIMIT,
        "the hook's used-up budget cut the recovery: {took:?}"
    );
    Ok(())
}

/// The writes of a live session end keep a limit each after its rules used up theirs, and an end
/// whose status write hit that limit is not acknowledged as done.
#[test]
fn a_live_session_end_keeps_its_own_limit() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let (door, script) = scripted(&hub, &[Step::Held], RESERVE);
    let (audit, session) = (Held::on(&hub, AUDIT)?, Held::end_status(&hub)?);
    let started = Instant::now();
    script.deliver();
    let answer = block_on(ended(&door, &end(&hub, "exit")))?;
    let took = started.elapsed();
    session.release()?;
    audit.release()?;
    ended_at(hooks(&script)?[0][0], LIMIT);
    assert!(
        took + SLACK > LIMIT * 2,
        "the rules' used-up budget cut the end: {took:?}"
    );
    assert!(answer.is_err(), "the end counts as done without its write");
    Ok(())
}
