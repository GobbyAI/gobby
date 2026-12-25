//! A hook whose run's row moves between the hook's admission and its registration (#27277).
//!
//! The receipt sweep runs after a hook's admission and before its row is looked up, so a sweep
//! that runs the seat's compact start gives that order every time. A tool decision has no sweep.
//! For it a holder of `projects` makes the same move: the admission does not read that table, and
//! every later read of a session row does.

use std::sync::{OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use gobby_daemon::front_door::hook_execution::lanes::{
    LaneOverrides, PendingReceiptSweep, SweepMode,
};

use super::*;

/// Runs the compact start once, inside the first sweep.
struct Between {
    door: OnceLock<Weak<HookExecution>>,
    start: Mutex<Option<Delivery>>,
}

impl PendingReceiptSweep for Between {
    fn sweep<'a>(
        &'a self,
        _scope: &'a EpochScope,
        _mode: SweepMode,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        let start = self.start.lock().ok().and_then(|mut start| start.take());
        let door = self.door.get().and_then(Weak::upgrade);
        Box::pin(async move {
            if let (Some(start), Some(door)) = (start, door) {
                door.execute(start.admitted())
                    .await
                    .map_err(|error| anyhow!("{error:?}"))?;
            }
            Ok(())
        })
    }
}

struct Swept(Arc<Between>);

impl LaneOverrides for Swept {
    fn receipt_sweep(&self) -> Option<Arc<dyn PendingReceiptSweep>> {
        Some(Arc::clone(&self.0) as Arc<dyn PendingReceiptSweep>)
    }
}

/// The door that runs `start` inside the first hook it gets.
fn door_with(hub: &Hub, start: Delivery) -> Result<Arc<HookExecution>> {
    let between = Arc::new(Between {
        door: OnceLock::new(),
        start: Mutex::new(Some(start)),
    });
    let door = Arc::new(binding(
        hub,
        Parts {
            codex: Some(session_codex_observations(Some(hub.home.as_path()))),
            lanes: Some(Arc::new(Swept(Arc::clone(&between)))),
            ..Parts::with(&Recorder::new(allow))
        },
    ));
    between
        .door
        .set(Arc::downgrade(&door))
        .map_err(|_| anyhow!("the door is set once"))?;
    Ok(door)
}

/// The run's seat waiting for its handoff, and its compact start under `NEW`.
fn compacting(source: &str, cli: Cli) -> Result<(Hub, Delivery, Option<PathBuf>)> {
    let mut hub = hub(source)?;
    hub.home = hub.home.canonicalize()?;
    seat(&hub, cli, "awaiting_handoff")?;
    let mut compact = start(&hub, source, cli, "compact", NEW)?;
    let transcript = (source == "claude")
        .then(|| new_transcript(&hub))
        .transpose()?;
    if let Some(transcript) = &transcript {
        compact.input["transcript_path"] = json!(transcript);
    }
    Ok((hub, compact, transcript))
}

/// A hook of the old conversation. A resume registers its row at once.
fn late(hub: &Hub, named: Named) -> Value {
    let mut input = hook(hub, named, OWN_CONVERSATION);
    if named.1 == "SessionStart" {
        input["source"] = json!("resume");
    }
    input
}

fn refused() -> Result<(), String> {
    Err(format!(
        "{:?}",
        AdapterExecutionError::Forbidden {
            code: "session_claimant_mismatch"
        }
    ))
}

/// A run's hook is admitted under the old conversation, then the compact start moves the run's
/// row. The hook is refused and stores nothing: the old conversation gets no second row, the
/// run's row stays as the compact start left it, and Claude's held start is still replayed.
#[test]
fn a_hook_admitted_before_the_compact_registers_no_second_row() -> Result<()> {
    let cli = Cli::own()?;
    let mut wrong = Vec::new();
    for named in HOOKS.into_iter().filter(|named| named.1 != "PreToolUse") {
        let (alone, compact, _) = compacting(named.2, cli)?;
        accepted(&alone, &compact)?;
        let moved = own(&alone)?;
        assert_eq!(moved.0, NEW);
        for header in [true, false] {
            let case = format!("{} {} header: {header}", named.2, named.1);
            let (hub, compact, transcript) = compacting(named.2, cli)?;
            let door = door_with(&hub, compact)?;
            let mut hook = from_run(named, late(&hub, named));
            if !header {
                hook.header = None;
            }
            let answer = through(&door, &hook)?;
            let found = (answer, own(&hub)?, stored(&hub, OWN_CONVERSATION)?);
            if found != (refused(), moved.clone(), 0) {
                wrong.push(format!("{case}: {found:?}"));
                continue;
            }
            let Some(transcript) = transcript else {
                continue;
            };
            std::fs::write(&transcript, format!("{{}}\n{}", boundary("b1")))?;
            let tool = super::named("claude", "PreToolUse")?;
            let mut next = from_process(tool, super::hook(&hub, tool, NEW), cli);
            next.input["transcript_path"] = json!(transcript);
            for _ in 0..2 {
                assert_eq!(through(&door, &next)?, Ok(()), "{case}");
            }
            let replayed = (NEW.to_owned(), "active".to_owned());
            assert_eq!(own(&hub)?, replayed, "{case}");
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// Control: the same order with a hook of no run. It registers its conversation as ever.
#[test]
fn a_session_of_no_run_registers_after_the_compact() -> Result<()> {
    let cli = Cli::own()?;
    for named in HOOKS.into_iter().filter(|named| named.1 != "PreToolUse") {
        let case = format!("{} {}", named.2, named.1);
        let (hub, compact, _) = compacting(named.2, cli)?;
        let door = door_with(&hub, compact)?;
        let hook = sent(named, late(&hub, named));
        assert_eq!(through(&door, &hook)?, Ok(()), "{case}");
        assert_eq!(own(&hub)?.0, NEW, "{case}");
        assert_eq!(stored(&hub, OWN_CONVERSATION)?, 1, "{case}");
    }
    Ok(())
}

/// Holds `projects`, waits until the hook waits for it, then runs `change` and lets go. Answers
/// whether the hook waited.
fn change_while_a_hook_waits(url: &str, held: &mpsc::Sender<()>, change: &str) -> Result<bool> {
    let mut client = connect_readwrite_without_grant(url)?;
    let mut tx = client.transaction()?;
    tx.batch_execute("LOCK TABLE projects IN ACCESS EXCLUSIVE MODE")?;
    held.send(())?;
    // pg_locks is read live on every statement, so each round trip paces the loop. The deadline
    // is a failsafe only.
    let failsafe = Instant::now() + Duration::from_secs(20);
    let mut waited = false;
    while !waited && Instant::now() < failsafe {
        waited = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                  WHERE relation = 'projects'::regclass AND NOT granted
                    AND database = (SELECT oid FROM pg_database
                                    WHERE datname = current_database()))",
                &[],
            )?
            .get(0);
    }
    tx.batch_execute(change)?;
    tx.commit()?;
    Ok(waited)
}

/// The same order for a tool decision, which is refused and never allowed. The second case has
/// another session take the old conversation in between: the run's hook leaves its row alone.
#[test]
fn a_tool_decision_admitted_before_the_compact_is_refused() -> Result<()> {
    let compact = format!(
        "UPDATE sessions SET external_id = '{NEW}', transcript_path = NULL WHERE id = '{OWN}';"
    );
    let mut wrong = Vec::new();
    for named in HOOKS.into_iter().filter(|named| named.1 == "PreToolUse") {
        for (header, taken) in [(true, false), (false, false), (true, true), (false, true)] {
            let hub = hub(named.2)?;
            let hook = {
                let mut hook = from_run(named, late(&hub, named));
                if !header {
                    hook.header = None;
                }
                hook
            };
            let take = format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ('{SEAT}', '{OWN_CONVERSATION}', '{HUB}', '{}', '{PROJECT}', 'paused');",
                named.2
            );
            let change = format!("{compact}{}", if taken { &take } else { "" });
            let door = door(&hub);
            let (held, holds) = mpsc::channel();
            let (answer, waited) = std::thread::scope(|threads| -> Result<_> {
                let holder =
                    threads.spawn(|| change_while_a_hook_waits(hub.database.url(), &held, &change));
                holds.recv_timeout(Duration::from_secs(20))?;
                let answer = through(&door, &hook)?;
                Ok((answer, holder.join().expect("the lock holder ends")?))
            })?;
            let case = format!("{} header: {header} taken: {taken}", named.2);
            assert!(waited, "{case}: the hook did not wait");
            let other = if taken {
                status(&hub, SEAT)?
            } else {
                String::new()
            };
            let found = (answer, own(&hub)?, stored(&hub, OWN_CONVERSATION)?, other);
            let kept = (
                refused(),
                (NEW.to_owned(), "interrupted".to_owned()),
                i64::from(taken),
                if taken { "paused" } else { "" }.to_owned(),
            );
            if found != kept {
                wrong.push(format!("{case}: {found:?}"));
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}
