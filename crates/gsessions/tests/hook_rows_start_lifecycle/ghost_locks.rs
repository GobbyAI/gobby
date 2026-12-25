//! A compact start and a compact recovery scan the later terminal rows of the machine for
//! ghosts and delete them. A message insert checks foreign keys on two of the same rows, in
//! either order, and must not deadlock with either of them.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::session_variables::{SessionVariableMutation, advisory_lock_keys};
use gobby_core::write_fence::WriteFence;
use gobby_sessions::hook_rows::{CompactRecovery, HookRows, start_refresh::CompactRefresh};
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_postgres::Client;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::support::{MACHINE, SESSION, with_fixture};
use super::{SCOPE, TARGET, set_up_terminal, start_target};

/// The later rows, in the order the scan reads them.
const FIRST: Uuid = Uuid::from_u128(0x32000000000040008000000000000081);
const LAST: Uuid = Uuid::from_u128(0x32000000000040008000000000000082);
pub(super) const LIMIT: Duration = Duration::from_secs(20);
/// Well past the five seconds that either door may wait for a ghost in use.
const PAST_BOUND: Duration = Duration::from_secs(12);

/// The process of [`SESSION`], which makes an empty later row its ghost, and another one.
const OWN: i32 = 73;
const OTHER: i32 = 74;

const LEASE: &str = "ghost-locks-fixture";
pub(super) const MESSAGE: &str = "INSERT INTO inter_session_messages
     (id, from_session, to_session, content, priority, sent_at, message_type, metadata_json)
     VALUES (gen_random_uuid(), $1, $2, 'fixture', 'normal', NOW(), 'message', NULL)";

/// The two functions that delete ghosts.
#[derive(Clone, Copy, Debug)]
enum Door {
    Refresh,
    Recover,
}

const DOORS: [Door; 2] = [Door::Refresh, Door::Recover];

#[derive(Debug, PartialEq)]
enum Answer {
    Activated,
    Conflict,
    Other(String),
}

impl Door {
    async fn enter(self, pool: &Pool) -> Answer {
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(pool, &status, None, MACHINE);
        match self {
            Self::Refresh => match rows.refresh_compact_start(start_target(TARGET), None).await {
                Ok(CompactRefresh::Activated(_)) => Answer::Activated,
                Ok(CompactRefresh::Conflict) => Answer::Conflict,
                other => Answer::Other(format!("{other:?}")),
            },
            Self::Recover => {
                let context = process(OWN);
                let context = context.as_object().expect("a JSON object");
                match rows
                    .recover_compact_in_scope(SESSION, SCOPE, TARGET.source, context)
                    .await
                {
                    Ok(CompactRecovery::Recovered(_)) => Answer::Activated,
                    Ok(CompactRecovery::Conflict(_)) => Answer::Conflict,
                    Ok(CompactRecovery::Ambiguous(_)) => Answer::Other("ambiguous".into()),
                    Ok(CompactRecovery::Changed) => Answer::Other("changed".into()),
                    Err(error) => Answer::Other(format!("{error:?}")),
                }
            }
        }
    }
}

fn process(pid: i32) -> Value {
    json!({"parent_pid": pid, "parent_create_time": 11, "tty": "/dev/fixture"})
}

/// Connections beside the pool under test.
pub(super) fn others(url: &str) -> Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-test-sessions".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?)
}

/// Waits until `count` connections of this test's database wait for a lock.
pub(super) async fn lock_waits(observer: &Client, count: i64) -> Result<()> {
    while observer
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
            &[],
        )
        .await?
        .get::<_, i64>(0)
        < count
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// Makes [`SESSION`] a compacted session that either door accepts, and the later rows anew,
/// each empty and on its process. Removes every message.
async fn seed(pool: &Pool, client: &Client, first: i32, last: i32) -> Result<()> {
    set_up_terminal(pool).await?;
    client
        .execute(
            "UPDATE sessions SET status = 'awaiting_handoff' WHERE id = $1",
            &[&SESSION],
        )
        .await?;
    client
        .execute("DELETE FROM inter_session_messages", &[])
        .await?;
    client
        .execute(
            "DELETE FROM sessions WHERE id IN ($1, $2)",
            &[&FIRST, &LAST],
        )
        .await?;
    for (id, seconds, pid) in [(FIRST, 1, first), (LAST, 2, last)] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       status, session_type, terminal_context, created_at)
                 SELECT $2, 'later-' || $3::int, machine_id, source, project_id, seq_num + $3,
                        'active', 'terminal', $4, created_at + make_interval(secs => $3)
                 FROM sessions WHERE id = $1",
                &[&SESSION, &id, &seconds, &process(pid)],
            )
            .await?;
    }
    Ok(())
}

async fn stored(client: &Client, id: Uuid) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE id = $1)",
            &[&id],
        )
        .await?
        .get(0))
}

pub(super) async fn messages(client: &Client) -> Result<i64> {
    Ok(client
        .query_one("SELECT count(*) FROM inter_session_messages", &[])
        .await?
        .get(0))
}

/// Runs `door` against one message in each direction between [`SESSION`] and a later row, and
/// between two later rows, all on `pid`. Answers what went wrong.
async fn against_messages(door: Door, pool: &Pool, url: &str, pid: i32) -> Result<Vec<String>> {
    let others = others(url)?;
    let mut holder = others.get().await?;
    let sender = others.get().await?;
    let observer = others.get().await?;
    let mut faults = Vec::new();
    for (label, from, to) in [
        ("last to current", LAST, SESSION),
        ("current to last", SESSION, LAST),
        ("last to first", LAST, FIRST),
        ("first to last", FIRST, LAST),
    ] {
        seed(pool, &observer, pid, pid).await?;
        // An ordinary update of the last row stops a scan that locks it, with every earlier
        // row locked. It does not stop a foreign key check, but it does stop a message that the
        // last row sends: `coordination_message_committed` locks the sender's row in full.
        let update = holder.transaction().await?;
        update
            .execute(
                "UPDATE sessions SET updated_at = NOW() WHERE id = $1",
                &[&LAST],
            )
            .await?;
        let ended = Notify::new();
        let compact = async {
            let answer = door.enter(pool).await;
            ended.notify_one();
            answer
        };
        let send = async {
            tokio::select! {
                waits = lock_waits(&observer, 1) => waits?,
                // Kept for the wait below.
                () = ended.notified() => ended.notify_one(),
            }
            let insert = async { sender.execute(MESSAGE, &[&from, &to]).await };
            tokio::pin!(insert);
            // The message and the door both wait, or the message alone once the door has ended.
            let both_wait = async {
                tokio::select! {
                    waits = lock_waits(&observer, 2) => waits,
                    () = ended.notified() => lock_waits(&observer, 1).await,
                }
            };
            let sent = tokio::select! {
                sent = &mut insert => Some(sent),
                waits = both_wait => {
                    waits?;
                    None
                }
            };
            update.commit().await?;
            anyhow::Ok(match sent {
                Some(sent) => sent,
                None => insert.await,
            })
        };
        let (compact, sent) = tokio::time::timeout(LIMIT, async { tokio::join!(compact, send) })
            .await
            .with_context(|| format!("{label}: {door:?} and the message did not end"))?;
        let refused = sent?.err().and_then(|error| error.code().cloned());
        // A message to a ghost may find it deleted. No other refusal is right.
        let answered = match (&compact, &refused) {
            (Answer::Activated, None) => true,
            (Answer::Activated, Some(code)) => {
                pid == OWN && *code == SqlState::FOREIGN_KEY_VIOLATION
            }
            (Answer::Conflict, None) => pid == OWN,
            _ => false,
        };
        let messages = messages(&observer).await?;
        if !answered || messages != i64::from(refused.is_none()) {
            faults.push(format!(
                "{label}: {compact:?}, message refusal {refused:?}, {messages} stored"
            ));
        }
    }
    Ok(faults)
}

#[test]
fn a_compact_start_does_not_deadlock_with_messages_of_unrelated_sessions() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let faults = against_messages(Door::Refresh, &pool, url, OTHER).await?;
        assert!(faults.is_empty(), "{faults:#?}");
        Ok(())
    })
}

#[test]
fn a_compact_start_does_not_deadlock_with_messages_of_its_ghosts() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let faults = against_messages(Door::Refresh, &pool, url, OWN).await?;
        assert!(faults.is_empty(), "{faults:#?}");
        Ok(())
    })
}

#[test]
fn a_compact_recovery_does_not_deadlock_with_messages_of_its_ghosts() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let faults = against_messages(Door::Recover, &pool, url, OWN).await?;
        assert!(faults.is_empty(), "{faults:#?}");
        Ok(())
    })
}

#[test]
fn a_ghost_is_removed_and_an_unrelated_row_stays() -> Result<()> {
    with_fixture("active", async |pool, _| {
        let client = pool.get().await?;
        for door in DOORS {
            seed(&pool, &client, OWN, OTHER).await?;
            assert_eq!(door.enter(&pool).await, Answer::Activated, "{door:?}");
            assert!(!stored(&client, FIRST).await?, "{door:?}: the ghost stays");
            assert!(
                stored(&client, LAST).await?,
                "{door:?}: the unrelated row is gone"
            );
        }
        Ok(())
    })
}

/// What `door` answers when `insert` holds the ghost [`FIRST`] uncommitted until the door waits
/// or ends, and whether the ghost is still there.
async fn against_held_insert(
    door: Door,
    pool: &Pool,
    url: &str,
    ghost: &str,
    insert: &str,
) -> Result<(Answer, bool, i64)> {
    let others = others(url)?;
    let client = others.get().await?;
    seed(pool, &client, OWN, OTHER).await?;
    client
        .execute(
            "UPDATE sessions SET status = $2 WHERE id = $1",
            &[&FIRST, &ghost],
        )
        .await?;
    against_held(door, pool, &others, insert).await
}

/// [`against_held_insert`] for any `write`, on rows that are seeded already.
async fn against_held(
    door: Door,
    pool: &Pool,
    others: &Pool,
    write: &str,
) -> Result<(Answer, bool, i64)> {
    let mut holder = others.get().await?;
    let observer = others.get().await?;
    let held = holder.transaction().await?;
    held.batch_execute(write).await?;
    let ended = Notify::new();
    let compact = async {
        let answer = door.enter(pool).await;
        ended.notify_one();
        answer
    };
    let release = async {
        tokio::select! {
            waits = lock_waits(&observer, 1) => waits?,
            () = ended.notified() => {}
        }
        held.commit().await?;
        anyhow::Ok(())
    };
    let (answer, released) = tokio::time::timeout(LIMIT, async { tokio::join!(compact, release) })
        .await
        .with_context(|| format!("{door:?} did not end"))?;
    released?;
    let kept = stored(&observer, FIRST).await?;
    Ok((answer, kept, messages(&observer).await?))
}

/// A message between the unrelated row and the ghost, so nothing holds [`SESSION`].
fn message_to_ghost() -> String {
    MESSAGE
        .replace("$1", &format!("'{LAST}'"))
        .replace("$2", &format!("'{FIRST}'"))
}

#[test]
fn a_message_in_flight_to_an_active_ghost_is_a_conflict() -> Result<()> {
    with_fixture("active", async |pool, url| {
        for door in DOORS {
            assert_eq!(
                against_held_insert(door, &pool, url, "active", &message_to_ghost()).await?,
                (Answer::Conflict, true, 1),
                "{door:?}: (answer, ghost kept, messages)"
            );
        }
        Ok(())
    })
}

#[test]
fn a_message_in_flight_to_an_ended_ghost_keeps_it() -> Result<()> {
    with_fixture("active", async |pool, url| {
        for door in DOORS {
            assert_eq!(
                against_held_insert(door, &pool, url, "expired", &message_to_ghost()).await?,
                (Answer::Activated, true, 1),
                "{door:?}: (answer, ghost kept, messages)"
            );
        }
        Ok(())
    })
}

#[test]
fn an_insert_that_does_not_count_as_a_reference_leaves_the_ghost_to_be_deleted() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let variables = format!(
            "INSERT INTO session_variables (session_id, variables) VALUES ('{FIRST}', '{{}}')"
        );
        for door in DOORS {
            assert_eq!(
                against_held_insert(door, &pool, url, "active", &variables).await?,
                (Answer::Activated, false, 0),
                "{door:?}: (answer, ghost kept, messages)"
            );
        }
        Ok(())
    })
}

#[test]
fn the_variables_key_is_taken_before_the_session_row() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let mut holder = others.get().await?;
        let observer = others.get().await?;
        let keys = advisory_lock_keys(&SessionVariableMutation {
            session_id: SESSION,
        });
        for door in DOORS {
            seed(&pool, &observer, OWN, OTHER).await?;
            let held = holder.transaction().await?;
            for key in &keys {
                held.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[key])
                    .await?;
            }
            let ended = Notify::new();
            let compact = async {
                let answer = door.enter(&pool).await;
                ended.notify_one();
                answer
            };
            let release = async {
                let waited = tokio::select! {
                    waits = lock_waits(&observer, 1) => { waits?; true }
                    () = ended.notified() => false,
                };
                // The waiting door holds no lock on the row yet.
                let free = observer
                    .execute(
                        "SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE NOWAIT",
                        &[&SESSION],
                    )
                    .await
                    .is_ok();
                held.commit().await?;
                anyhow::Ok((waited, free))
            };
            let (answer, released) =
                tokio::time::timeout(LIMIT, async { tokio::join!(compact, release) })
                    .await
                    .with_context(|| format!("{door:?} did not end"))?;
            assert_eq!(
                (released?, answer),
                ((true, true), Answer::Activated),
                "{door:?}: ((waited for the key, row free), answer)"
            );
        }
        Ok(())
    })
}

/// [`SESSION`]'s row and variables, and whether its ghost is there.
async fn state(client: &Client) -> Result<(Value, bool)> {
    let session = client
        .query_one(
            "SELECT jsonb_build_object('session', to_jsonb(s), 'variables', v.variables)
             FROM sessions s JOIN session_variables v ON v.session_id = s.id WHERE s.id = $1",
            &[&SESSION],
        )
        .await?
        .get(0);
    Ok((session, stored(client, FIRST).await?))
}

/// An update of the variables takes no lock on the session row.
#[test]
fn unclaimed_edits_in_flight_on_an_active_ghost_are_kept() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let client = others.get().await?;
        let edits = json!({"/fixture": {"kept.rs": {"digest": null, "edited_at": 1.0}}});
        let update = format!(
            "UPDATE session_variables
             SET variables = jsonb_build_object('session_unclaimed_edits', '{edits}'::jsonb)
             WHERE session_id = '{FIRST}'"
        );
        let mut found = Vec::new();
        for door in DOORS {
            seed(&pool, &client, OWN, OTHER).await?;
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, '{}')",
                    &[&FIRST],
                )
                .await?;
            let (answer, kept, _) = against_held(door, &pool, &others, &update).await?;
            let stored: Option<Value> = client
                .query_opt(
                    "SELECT variables -> 'session_unclaimed_edits' FROM session_variables
                     WHERE session_id = $1",
                    &[&FIRST],
                )
                .await?
                .and_then(|row| row.get(0));
            found.push((answer, kept, stored));
        }
        let expected = (Answer::Conflict, true, Some(edits));
        assert!(
            found.iter().all(|one| *one == expected),
            "(answer, ghost kept, edits) of {DOORS:?}: {found:#?}"
        );
        Ok(())
    })
}

/// Holds the ghost twice: until `door` waits for it, and again before the second attempt can
/// reach it. The variables key stops that attempt in between. Answers whether there was one.
async fn hold_twice(
    holder: &mut Client,
    keys: &mut Client,
    observer: &Client,
    ended: &Notify,
) -> Result<bool> {
    // It does not count as a reference, so only the second hold can make a conflict.
    let first = holder.transaction().await?;
    first
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, '{}')",
            &[&FIRST],
        )
        .await?;
    tokio::select! {
        waits = lock_waits(observer, 1) => waits?,
        () = ended.notified() => return Ok(false),
    }
    let key = keys.transaction().await?;
    for name in advisory_lock_keys(&SessionVariableMutation {
        session_id: SESSION,
    }) {
        let free: bool = key
            .query_one("SELECT pg_try_advisory_xact_lock(hashtext($1))", &[&name])
            .await?
            .get(0);
        if !free {
            // The door waits with its transaction still open.
            first.commit().await?;
            return Ok(false);
        }
    }
    first.commit().await?;
    tokio::select! {
        waits = lock_waits(observer, 1) => waits?,
        () = ended.notified() => return Ok(false),
    }
    let second = holder.transaction().await?;
    second.execute(MESSAGE, &[&LAST, &FIRST]).await?;
    key.commit().await?;
    ended.notified().await;
    second.rollback().await?;
    Ok(true)
}

#[test]
fn a_ghost_in_use_at_both_attempts_is_a_conflict_that_changes_nothing() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let mut holder = others.get().await?;
        let mut keys = others.get().await?;
        let observer = others.get().await?;
        let mut found = Vec::new();
        for door in DOORS {
            seed(&pool, &observer, OWN, OTHER).await?;
            let before = state(&observer).await?;
            let ended = Notify::new();
            let compact = async {
                let answer = door.enter(&pool).await;
                ended.notify_one();
                answer
            };
            let hold = hold_twice(&mut holder, &mut keys, &observer, &ended);
            let (answer, retried) =
                tokio::time::timeout(LIMIT, async { tokio::join!(compact, hold) })
                    .await
                    .with_context(|| format!("{door:?} did not end"))?;
            found.push((answer, retried?, state(&observer).await? == before));
        }
        assert!(
            found
                .iter()
                .all(|one| *one == (Answer::Conflict, true, true)),
            "(answer, second attempt, nothing changed) of {DOORS:?}: {found:#?}"
        );
        Ok(())
    })
}

#[test]
fn a_ghost_in_use_past_the_wait_bound_is_a_conflict_that_changes_nothing() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let mut holder = others.get().await?;
        let observer = others.get().await?;
        let mut found = Vec::new();
        for door in DOORS {
            seed(&pool, &observer, OWN, OTHER).await?;
            let before = state(&observer).await?;
            let held = holder.transaction().await?;
            held.batch_execute(&message_to_ghost()).await?;
            let compact = door.enter(&pool);
            tokio::pin!(compact);
            let alone = tokio::time::timeout(PAST_BOUND, &mut compact).await.ok();
            let unchanged = state(&observer).await? == before;
            held.rollback().await?;
            if alone.is_none() {
                // Lets the statement end, so that the next door starts clean.
                compact.await;
            }
            found.push((alone, unchanged));
        }
        assert!(
            found
                .iter()
                .all(|one| *one == (Some(Answer::Conflict), true)),
            "(answer without a release, nothing changed) of {DOORS:?}: {found:#?}"
        );
        Ok(())
    })
}

#[test]
fn a_configured_wait_replaces_the_default() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let mut holder = others.get().await?;
        let observer = others.get().await?;
        seed(&pool, &observer, OWN, OTHER).await?;
        let held = holder.transaction().await?;
        held.batch_execute(&message_to_ghost()).await?;
        let status: StatusSink = Arc::new(|_| {});
        let configured = json!({"hooks.compact_ghost_wait_seconds": 0.2});
        let rows = HookRows::new(&pool, &status, None, MACHINE)
            .with_ghost_wait(configured.as_object().context("a JSON object")?);
        // Below the default of five seconds.
        let answer = tokio::time::timeout(
            Duration::from_secs(3),
            rows.refresh_compact_start(start_target(TARGET), None),
        )
        .await
        .context("the compact start waited past its configured bound")?;
        assert!(matches!(answer, Ok(CompactRefresh::Conflict)), "{answer:?}");
        held.rollback().await?;
        Ok(())
    })
}

#[test]
fn a_lost_lease_changes_nothing() -> Result<()> {
    with_fixture("active", async |pool, url| {
        let others = others(url)?;
        let client = others.get().await?;
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 2, 'fixture')",
                &[&LEASE],
            )
            .await?;
        for door in DOORS {
            // The hub's epoch, for the seed and for the control below.
            pool.rebind_fence(WriteFence::new(LEASE, 2));
            seed(&pool, &client, OWN, OTHER).await?;
            let before = state(&client).await?;

            pool.rebind_fence(WriteFence::new(LEASE, 1));
            let superseded = door.enter(&pool).await;
            assert!(
                matches!(superseded, Answer::Other(_)),
                "{door:?}: {superseded:?}"
            );
            assert_eq!(state(&client).await?, before, "{door:?}: superseded");

            pool.revoke_fence();
            let revoked = door.enter(&pool).await;
            assert!(matches!(revoked, Answer::Other(_)), "{door:?}: {revoked:?}");
            assert_eq!(state(&client).await?, before, "{door:?}: revoked");

            pool.rebind_fence(WriteFence::new(LEASE, 2));
            assert_eq!(door.enter(&pool).await, Answer::Activated, "{door:?}: held");
            assert!(!stored(&client, FIRST).await?, "{door:?}: the ghost stays");
        }
        Ok(())
    })
}
