//! A hook's database transaction ends at most `hooks.adapter_timeout` after its own start, so a
//! lock another session holds never keeps a hook and its connection waiting without end. Work
//! outside a hook, and a hook that is slow without waiting on the database, are not cut.

use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, ensure};
use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_execution::HookExecution;
use gobby_ingress::adapter_execution::{AdapterExecution, AdapterExecutionError, AdapterOutcome};
use gobby_sessions::progress::{classify_tool_start, record_event};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{Delivery, EXTERNAL, HUB, Parts, Recorder, SESSION, allow, binding};
use super::tool::{CALL, Claimed, bash};

const LIMIT: Duration = Duration::from_secs(3);
/// Several limits: a hook still running then waits without one.
const UNLIMITED: Duration = Duration::from_secs(20);

/// Blocks an insert into `loop_progress` and nothing else a hook does.
const PROGRESS: &str = "LOCK TABLE loop_progress IN SHARE MODE";
/// Blocks every write that refers to the session.
const SESSION_ROW: &str =
    "SELECT 1 FROM sessions WHERE id = '11111111-2222-4333-8444-555555555555' FOR UPDATE";

/// A lock another connection holds until it is released or dropped.
struct Held {
    release: Option<mpsc::Sender<()>>,
    holder: Option<JoinHandle<Result<()>>>,
}

impl Held {
    fn new(claimed: &Claimed, lock: &'static str) -> Result<Self> {
        let url = claimed.hub.database.url().to_owned();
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
    let mut parts = Parts::with(&Recorder::new(reply));
    parts.config = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([(
            "hooks.adapter_timeout".to_owned(),
            json!(LIMIT.as_secs_f64()),
        )])),
    };
    binding(&claimed.hub, parts)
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
        // Either answer ends the hook; the row is about the wait.
        let _answer = ended(&door, &tool_start(&claimed, CALL)).await?;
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
    let (first, second) = (
        tool_start(&claimed, "call-first"),
        tool_start(&claimed, "call-second"),
    );
    let took = block_on(async {
        let started = Instant::now();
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

/// The limit is the door's, not the progress write's: a session start ends the same way.
#[test]
fn a_session_start_on_a_held_session_row_ends_too() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let door = door(&claimed, allow);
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
    block_on(async {
        let _answer = ended(&door, &start).await?;
        pool_is_whole(&claimed).await
    })?;
    held.release()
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
