//! A hook's database transaction ends at most `hooks.adapter_timeout` after its own start, so a
//! lock another session holds never keeps a hook and its connection waiting without end. Work
//! outside a hook, and a hook that is slow without waiting on the database, are not cut.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, ensure};
use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::{EpochScope, Ledger};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::HookExecution;
use gobby_ingress::adapter_execution::{AdapterExecution, AdapterExecutionError, AdapterOutcome};
use gobby_ingress::{Door, Replay, ReplayOutcome};
use gobby_sessions::progress::{classify_tool_start, record_event};
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::engine::eval_context::DEFAULT_BLOCKING_CALL_RESERVE;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{
    Delivery, EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, SESSION, allow, binding,
};
use super::session_end::{ENVELOPE_ID, end, fenced_hub, queued_end};
use super::tool::{CALL, Claimed, bash};

mod budget;
mod gate;

const LIMIT: Duration = Duration::from_secs(3);
/// Several limits: a hook still running then waits without one.
const UNLIMITED: Duration = Duration::from_secs(20);

/// Blocks an insert into `loop_progress` and nothing else a hook does.
const PROGRESS: &str = "LOCK TABLE loop_progress IN SHARE MODE";
/// Blocks every write that refers to the session.
const SESSION_ROW: &str =
    "SELECT 1 FROM sessions WHERE id = '11111111-2222-4333-8444-555555555555' FOR UPDATE";
/// Blocks a queued message and nothing else a recovery does.
const MESSAGES: &str = "LOCK TABLE inter_session_messages IN SHARE MODE";
/// Blocks a write to a table no hook here writes by itself.
const AUDIT: &str = "LOCK TABLE workflow_audit_log IN SHARE MODE";

/// A lock another connection holds until it is released or dropped.
struct Held {
    release: Option<mpsc::Sender<()>>,
    holder: Option<JoinHandle<Result<()>>>,
}

impl Held {
    fn new(claimed: &Claimed, lock: &'static str) -> Result<Self> {
        Self::on(&claimed.hub, lock)
    }

    fn on(hub: &Hub, lock: &'static str) -> Result<Self> {
        let url = hub.database.url().to_owned();
        let (ready, taken) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let holder = thread::spawn(move || {
            let mut client = connect_readwrite_without_grant(&url)?;
            let mut held = client.transaction()?;
            held.batch_execute(lock)?;
            ready.send(())?;
            // An error is the row's end, which releases the lock too.
            let _ = released.recv();
            held.rollback()?;
            Ok(())
        });
        let held = Self {
            release: Some(release),
            holder: Some(holder),
        };
        taken.recv().context("the lock was not taken")?;
        Ok(held)
    }

    /// Holds the updates of `table` that match `when`, and nothing else.
    fn updates(hub: &Hub, table: &str, when: &str) -> Result<Self> {
        connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
            "CREATE FUNCTION wait_for_holder() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN PERFORM pg_advisory_xact_lock_shared(27453); RETURN NEW; END $$;
             CREATE TRIGGER held_update BEFORE UPDATE ON {table} FOR EACH ROW
                 WHEN ({when}) EXECUTE FUNCTION wait_for_holder()"
        ))?;
        Self::on(hub, "SELECT pg_advisory_xact_lock(27453)")
    }

    /// Holds the write that ends the session, and none before it.
    fn end_status(hub: &Hub) -> Result<Self> {
        Self::updates(hub, "sessions", "NEW.status = 'expired'")
    }

    fn release(mut self) -> Result<()> {
        self.release = None;
        self.holder
            .take()
            .context("the holder")?
            .join()
            .map_err(|_| anyhow!("the holder panicked"))?
    }
}

fn door(claimed: &Claimed, reply: fn() -> Result<DriverOutcome, DriverError>) -> HookExecution {
    door_with(&claimed.hub, &Recorder::new(reply))
}

fn door_with<D: RuleDriver + 'static>(hub: &Hub, driver: &Arc<D>) -> HookExecution {
    let mut parts = Parts::with(driver);
    parts.config = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([(
            "hooks.adapter_timeout".to_owned(),
            json!(LIMIT.as_secs_f64()),
        )])),
    };
    binding(hub, parts)
}

fn delivery(hook_type: &'static str, input: Value, envelope: &str) -> Delivery {
    Delivery::claude(hook_type, EpochScope::Local, input)
        .header(SESSION)
        .envelope(envelope)
}

fn tool_start(claimed: &Claimed, call: &str) -> Delivery {
    delivery(
        "pre-tool-use",
        claimed.claude("PreToolUse", "Bash", bash("cargo test"), Some(call)),
        "n-1766200000100-start",
    )
}

fn tool_result(claimed: &Claimed) -> Delivery {
    delivery(
        "post-tool-use",
        claimed.claude("PostToolUse", "Bash", bash("cargo test"), Some(CALL)),
        "n-1766200000101-result",
    )
}

type Answer = Result<AdapterOutcome, AdapterExecutionError>;

/// The door's answer, or an error once no limit can explain the wait.
async fn ended(door: &HookExecution, delivery: &Delivery) -> Result<Answer> {
    tokio::time::timeout(UNLIMITED, door.execute(delivery.admitted()))
        .await
        .context("the hook waits on the held lock without a limit")
}

fn block_on<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(work)
}

/// Every connection of the pool can be lent at once.
async fn pool_is_whole(claimed: &Claimed) -> Result<()> {
    let _first = claimed.hub.pool.get().await.context("one connection")?;
    let _second = claimed.hub.pool.get().await.context("both connections")?;
    Ok(())
}

/// (starts, completions) stored for the session.
fn progress(claimed: &Claimed) -> Result<(i64, i64)> {
    let row = connect_readwrite_without_grant(claimed.hub.database.url())?.query_one(
        "SELECT COUNT(*) FILTER (WHERE progress_type = 'tool_started'),
                COUNT(*) FILTER (WHERE progress_type <> 'tool_started')
         FROM loop_progress WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

/// A before-tool hook on a held session row ends, stores nothing and gives its connection back.
#[test]
fn a_hook_on_a_held_session_row_ends_and_returns_its_connection() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let door = door(&claimed, allow);
    let held = Held::new(&claimed, SESSION_ROW)?;
    block_on(async {
        // The deadline the ingress derives from the limit.
        let start = tool_start(&claimed, CALL).deadline(Instant::now() + LIMIT);
        // Either answer ends the hook; the row is about the wait.
        let _answer = ended(&door, &start).await?;
        pool_is_whole(&claimed).await
    })?;
    held.release()?;
    assert_eq!(progress(&claimed)?, (0, 0));
    Ok(())
}

/// Two writes of one session end within one limit: the second one's wait for the first counts.
#[test]
fn two_held_writes_of_one_session_end_within_one_limit() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let door = door(&claimed, allow);
    let held = Held::new(&claimed, PROGRESS)?;
    let took = block_on(async {
        let started = Instant::now();
        // A tool decision's cutoff lies the default reserve before its deadline.
        let deadline = started + LIMIT + DEFAULT_BLOCKING_CALL_RESERVE;
        let (first, second) = (
            tool_start(&claimed, "call-first").deadline(deadline),
            tool_start(&claimed, "call-second").deadline(deadline),
        );
        let (first, second) = tokio::join!(ended(&door, &first), ended(&door, &second));
        // Either answer ends a hook; the row is about the wait.
        let _answers = (first?, second?);
        Ok(started.elapsed())
    })?;
    held.release()?;
    assert!(took >= LIMIT, "guard: the writes were not held: {took:?}");
    assert!(took < LIMIT * 2, "one after another: {took:?}");
    assert_eq!(progress(&claimed)?, (0, 0));
    Ok(())
}

/// An after-tool hook whose progress write hits the limit fails, so its envelope stays queued,
/// and its replay stores the completion once.
#[test]
fn a_held_completion_is_stored_once_by_the_replay() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let door = door(&claimed, allow);
    block_on(async { ended(&door, &tool_start(&claimed, CALL)).await })?
        .map_err(|error| anyhow!("guard: the start was refused: {error:?}"))?;
    ensure!(progress(&claimed)? == (1, 0), "guard: the start is stored");

    let held = Held::new(&claimed, PROGRESS)?;
    let result = tool_result(&claimed).deadline(Instant::now() + LIMIT);
    let answer = block_on(ended(&door, &result))?;
    held.release()?;
    assert!(
        answer.is_err(),
        "the hook counts as done without its completion"
    );
    assert_eq!(progress(&claimed)?, (1, 0));

    for _ in 0..2 {
        let mut replay = tool_result(&claimed).admitted();
        replay.replayed = true;
        block_on(async { Ok(door.execute(replay).await) })?
            .map_err(|error| anyhow!("the replay was refused: {error:?}"))?;
        assert_eq!(progress(&claimed)?, (1, 1));
    }
    Ok(())
}

/// Each transaction that waited for a lock until `stop`, as its backend and its start.
fn lock_waits(url: &str, stop: &mpsc::Receiver<()>) -> Result<BTreeSet<(i32, String)>> {
    let mut client = connect_readwrite_without_grant(url)?;
    let mut waits = BTreeSet::new();
    while let Err(mpsc::RecvTimeoutError::Timeout) = stop.recv_timeout(Duration::from_millis(20)) {
        let waiting = client.query(
            "SELECT pid, xact_start::text FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND xact_start IS NOT NULL",
            &[],
        )?;
        for wait in waiting {
            waits.insert((wait.try_get(0)?, wait.try_get(1)?));
        }
    }
    Ok(waits)
}

/// The limit is the door's, not the progress write's: a session start ends the same way. Once its
/// shared time is used up, each later transaction still gets the reserve, here 1 s.
#[test]
fn a_session_start_on_a_held_session_row_ends_too() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let mut parts = Parts::with(&Recorder::new(allow));
    parts.config = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            (
                "hooks.adapter_timeout".to_owned(),
                json!(LIMIT.as_secs_f64()),
            ),
            ("hooks.blocking_call_reserve".to_owned(), json!(1.0)),
        ])),
    };
    let door = binding(&claimed.hub, parts);
    let start = delivery(
        "session-start",
        json!({
            "session_id": EXTERNAL,
            "cwd": claimed.root,
            "machine_id": HUB,
            "hook_event_name": "SessionStart",
            "source": "startup",
        }),
        "n-1766200000102-session",
    );
    let held = Held::new(&claimed, SESSION_ROW)?;
    let (stop, stopped) = mpsc::channel();
    let url = claimed.hub.database.url().to_owned();
    let observer = thread::spawn(move || lock_waits(&url, &stopped));
    let started = Instant::now();
    let ran = block_on(async {
        let _answer = ended(&door, &start).await?;
        let took = started.elapsed();
        pool_is_whole(&claimed).await?;
        Ok(took)
    });
    drop(stop);
    let waits = observer
        .join()
        .map_err(|_| anyhow!("the observer panicked"))??;
    held.release()?;
    eprintln!("the start waited {} times: {ran:?}", waits.len());
    ran?;
    ensure!(!waits.is_empty(), "guard: no transaction waited");
    Ok(())
}

/// Two held ends of one session, then one that is free: none of the held ones counts as done, the
/// second finds what the first left and changes nothing in `effects`, and the last ends the
/// session. `effects` reads one text, what the steps before the status write store.
fn a_second_held_end_changes_nothing(hub: &Hub, end: &Delivery, effects: &str) -> Result<()> {
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    let mut read =
        |fact: &str| -> Result<String> { Ok(db.query_one(fact, &[])?.try_get::<_, String>(0)?) };
    let untouched = read(effects)?;
    let door = door_with(hub, &Recorder::new(allow));
    let held = Held::end_status(hub)?;
    let mut left = Vec::new();
    for _ in 0..2 {
        let started = Instant::now();
        let answer = block_on(ended(&door, end))?;
        let took = started.elapsed();
        ensure!(took >= LIMIT, "guard: the write was not held: {took:?}");
        assert!(answer.is_err(), "the end counts as done without its write");
        left.push(read(effects)?);
    }
    ensure!(left[0] != untouched, "guard: no step ran before the write");
    assert_eq!(left[0], left[1], "the second run of the steps changed them");
    held.release()?;
    block_on(ended(&door, end))?.map_err(|error| anyhow!("the free end failed: {error:?}"))?;
    let status = format!("SELECT status FROM sessions WHERE id = '{SESSION}'");
    assert_eq!(read(&status)?, "expired");
    Ok(())
}

/// The identity reset of an operator's clear runs again when the held end is repeated.
#[test]
fn a_repeated_operator_clear_resets_the_identity_once() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ('{SESSION}', '{{\"_agent_type\": \"end-fixture\", \"retained\": 2,
                              \"_agent_definition_keys\": [\"owned\"], \"owned\": 1}}')"
    ))?;
    a_second_held_end_changes_nothing(
        &hub,
        &end(&hub, "clear"),
        &format!("SELECT variables::text FROM session_variables WHERE session_id = '{SESSION}'"),
    )
}

/// The cancel request of a spawned session's clear is stored again when the held end is repeated.
#[test]
fn a_repeated_spawned_clear_requests_one_cancellation() -> Result<()> {
    const RUN: &str = "5d4c3b2a-1908-4f7e-8d6c-5b4a39281706";
    const PARENT: &str = "6e5d4c3b-2a19-4087-9e7d-6c5b4a392817";
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(PARENT, "clear-run-parent", HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{HUB}', '{PARENT}', '{SESSION}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}', status = 'awaiting_handoff'
         WHERE id = '{SESSION}'"
    ))?;
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionEnd",
        "reason": "clear",
        "terminal_context": {"gobby_agent_run_id": RUN},
    });
    let clear = Delivery::claude("session-end", EpochScope::Local, input)
        .header(SESSION)
        .agent_run();
    a_second_held_end_changes_nothing(
        &hub,
        &clear,
        "SELECT jsonb_agg(jsonb_build_array(id, status, pending_terminal_action,
                                            pending_terminal_reason) ORDER BY id)::text
         FROM agent_runs",
    )
}

/// A session end whose writes hit the limit is not acknowledged as done. Its queued delivery stays
/// queued while the write is held, and ends the session once.
#[test]
fn a_held_session_end_is_refused_and_its_replay_ends_the_session_once() -> Result<()> {
    let hub = fenced_hub()?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut db = connect_readwrite_without_grant(hub.database.url())?;
    let mut stored = || -> Result<(String, String)> {
        let row = db.query_one(
            "SELECT status, updated_at::text FROM sessions WHERE id::text = $1",
            &[&SESSION],
        )?;
        Ok((row.try_get(0)?, row.try_get(1)?))
    };
    let execution = Arc::new(door_with(&hub, &Recorder::new(allow)));
    let held = Held::end_status(&hub)?;
    let started = Instant::now();
    let answer = block_on(ended(&execution, &end(&hub, "exit")))?;
    let took = started.elapsed();
    ensure!(took >= LIMIT, "guard: the write was not held: {took:?}");
    assert!(answer.is_err(), "the end counts as done without its write");
    assert_ne!(stored()?.0, "expired");

    let envelope = queued_end(&hub);
    let inbox = hub.home.join("hook-inbox");
    std::fs::create_dir_all(&inbox)?;
    let ledger = Ledger::new(inbox);
    let queue = Door::default();
    let (machine, session) = (Uuid::parse_str(HUB)?, Uuid::parse_str(SESSION)?);
    let replay = || Replay {
        ledger: &ledger,
        envelope_id: ENVELOPE_ID,
        envelope: &envelope,
        hub: machine,
        session: Some(session),
        timeout: Duration::from_secs(5),
    };
    let pass = || {
        let execution = Arc::clone(&execution);
        block_on(async {
            Ok(queue
                .replay(replay(), |delivery| {
                    Box::pin(async move { execution.replay(delivery).await })
                })
                .await)
        })
    };
    assert_eq!(pass()?, ReplayOutcome::Failed, "the held end stays queued");
    assert_ne!(stored()?.0, "expired");
    held.release()?;
    assert_eq!(pass()?, ReplayOutcome::Settled);
    let first = stored()?;
    assert_eq!(first.0, "expired");
    let repeated = block_on(async {
        Ok(queue
            .replay(replay(), |_| panic!("a settled end was dispatched again"))
            .await)
    })?;
    assert_eq!(repeated, ReplayOutcome::Settled);
    assert_eq!(stored()?, first);
    Ok(())
}

/// Two failures of the session's turn are stored, so the next one is resumed after four seconds:
/// later than the limit.
fn third_failure(claimed: &Claimed) -> Result<Delivery> {
    let payload = json!({"turn_lifecycle": {
        "generation": 8, "turn_state": "active", "provider_error": {
            "generation": 7, "attempts": 2, "error_type": "server_error",
            "message": "Synthetic provider failure", "retryable": true
        }
    }});
    connect_readwrite_without_grant(claimed.hub.database.url())?.execute(
        "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
         VALUES ($1, $2, $1, $3::text::jsonb)
         ON CONFLICT (entry_id) DO UPDATE SET payload = EXCLUDED.payload",
        &[
            &format!("session:{SESSION}"),
            &SESSION,
            &payload.to_string(),
        ],
    )?;
    Ok(delivery(
        "stop-failure",
        json!({
            "session_id": EXTERNAL,
            "cwd": claimed.root,
            "machine_id": HUB,
            "hook_event_name": "StopFailure",
            "error": "server_error",
            "error_details": {"message": "Synthetic provider failure", "retryable": true},
        }),
        "n-1766200000103-failure",
    ))
}

const RESUME_QUEUED: &str = "SELECT EXISTS (SELECT 1 FROM inter_session_messages
     WHERE to_session::text = $1 AND message_type = 'provider_error_resume')";
const ATTENTION_RAISED: &str = "SELECT EXISTS (SELECT 1 FROM attention_states
     WHERE session_id = $1 AND state = 'blocked' AND reason = 'provider_error')";

async fn holds(pool: &Pool, fact: &str) -> Result<bool> {
    let row = pool.get().await?.query_one(fact, &[&SESSION]).await?;
    Ok(row.try_get(0)?)
}

/// Waits for `fact`, or fails once no limit can explain the wait.
async fn becomes_true(pool: &Pool, fact: &str) -> Result<()> {
    tokio::time::timeout(UNLIMITED, async {
        while !holds(pool, fact).await? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    })
    .await
    .context("the scheduled recovery waits on the held lock without a limit")?
}

/// Work a hook scheduled for later has the limit too, and still reports what it could not do.
#[test]
fn a_held_recovery_ends_and_raises_attention() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let failure = third_failure(&claimed)?;
    let door = door(&claimed, allow);
    block_on(async {
        ended(&door, &failure)
            .await?
            .map_err(|error| anyhow!("guard: the failed stop was refused: {error:?}"))?;
        let held = Held::new(&claimed, MESSAGES)?;
        becomes_true(&claimed.hub.pool, ATTENTION_RAISED).await?;
        assert!(!holds(&claimed.hub.pool, RESUME_QUEUED).await?);
        pool_is_whole(&claimed).await?;
        held.release()
    })
}

/// Control: each write starts its own limit, so work scheduled for later than one still writes.
#[test]
fn a_recovery_delayed_past_the_limit_still_writes() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let failure = third_failure(&claimed)?;
    let door = door(&claimed, allow);
    block_on(async {
        ended(&door, &failure)
            .await?
            .map_err(|error| anyhow!("guard: the failed stop was refused: {error:?}"))?;
        let scheduled = Instant::now();
        becomes_true(&claimed.hub.pool, RESUME_QUEUED).await?;
        ensure!(
            scheduled.elapsed() > LIMIT,
            "guard: the recovery ran within the limit"
        );
        Ok(())
    })
}

/// How a caller bounds its own write more tightly than the hook's limit.
#[derive(Clone, Copy, Debug)]
enum Tighter {
    Deadline,
    Local,
}

const TIGHT: Duration = Duration::from_millis(500);

/// Writes to the held audit table inside the hook, under the caller's own bound.
struct Bounded {
    pool: Arc<Pool>,
    bound: Tighter,
    write: Mutex<Option<(bool, Duration)>>,
}

impl RuleDriver for Bounded {
    fn evaluate<'a>(
        &'a self,
        _: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            const WRITE: &str = "DELETE FROM workflow_audit_log";
            let started = Instant::now();
            let written: Result<u64, TransactionError> = match self.bound {
                Tighter::Deadline => {
                    self.pool
                        .transaction_until((started + TIGHT).into(), None, async |txn| {
                            txn.execute(WRITE, &[]).await
                        })
                        .await
                }
                Tighter::Local => {
                    let local = "SET LOCAL lock_timeout = '500ms'";
                    self.pool
                        .transaction_with_local(Some(local), None, async |txn| {
                            txn.execute(WRITE, &[]).await
                        })
                        .await
                }
            };
            if let Ok(mut write) = self.write.lock() {
                *write = Some((written.is_ok(), started.elapsed()));
            }
            allow()
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// Control: a caller's own tighter bound still wins inside a hook.
#[test]
fn a_callers_tighter_bound_wins() -> Result<()> {
    for bound in [Tighter::Deadline, Tighter::Local] {
        let claimed = Claimed::new("claude")?;
        let driver = Arc::new(Bounded {
            pool: Arc::clone(&claimed.hub.pool),
            bound,
            write: Mutex::default(),
        });
        let door = door_with(&claimed.hub, &driver);
        let held = Held::new(&claimed, AUDIT)?;
        block_on(ended(&door, &tool_start(&claimed, CALL)))?
            .map_err(|error| anyhow!("{bound:?}: the hook was refused: {error:?}"))?;
        held.release()?;
        let write = *driver.write.lock().map_err(|_| anyhow!("the write"))?;
        let (written, took) = write.context("guard: the hook made no write")?;
        ensure!(!written, "guard: {bound:?}: the write was not held");
        assert!(took < LIMIT, "{bound:?}: the hook's limit won: {took:?}");
    }
    Ok(())
}

/// Control: a hook that is slow without waiting on the database still finishes.
#[test]
fn a_slow_hook_still_writes_after_the_limit() -> Result<()> {
    fn slowly() -> Result<DriverOutcome, DriverError> {
        thread::sleep(LIMIT + Duration::from_millis(500));
        allow()
    }
    let claimed = Claimed::new("claude")?;
    let door = door(&claimed, slowly);
    let started = Instant::now();
    block_on(async { ended(&door, &tool_start(&claimed, CALL)).await })?
        .map_err(|error| anyhow!("the slow hook was refused: {error:?}"))?;
    ensure!(started.elapsed() > LIMIT, "guard: the hook was not slow");
    assert_eq!(progress(&claimed)?, (1, 0));
    Ok(())
}

/// Control: a fence capture that no hook opened carries no limit.
#[test]
fn a_write_outside_a_hook_waits_past_the_limit() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let session = Uuid::parse_str(SESSION)?;
    let held = Held::new(&claimed, PROGRESS)?;
    block_on(async {
        let pool = &claimed.hub.pool;
        let event = classify_tool_start("Bash", &json!({}), chrono::Utc::now());
        let write = pool
            .capture_fence()
            .scope(record_event(pool, session, Some(CALL), event));
        tokio::pin!(write);
        ensure!(
            tokio::time::timeout(LIMIT * 2, &mut write).await.is_err(),
            "the write ended while its table was held"
        );
        held.release()?;
        write.await?;
        Ok(())
    })?;
    assert_eq!(progress(&claimed)?, (1, 0));
    Ok(())
}
