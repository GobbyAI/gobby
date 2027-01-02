//! The session binding a claim merge rechecks under its locks: the admitted row, in its own
//! project, or nothing is stored.
//!
//! Synthetic sessions, tasks, machines and projects only.

use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableMutation, advisory_lock_keys};
use gobby_workflows::engine::driver::{
    DriverError, DriverOutcome, PassProject, RuleDriver, SessionBinding,
};
use gobby_workflows::engine::native_driver::{ClaimMerge, DriverStore, HubDriverStore};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::driver_cases::{
    Admission, DriverLifecycle, LifecycleContext, ObserveNote, PassRunner, Probe, event, input,
    note_row, step_binding, subject_with_store,
};
use super::{
    WAITING_FOR_VARIABLES, fixture_pool, fixture_runtime, migrated_database, seed_step_fixture,
};

const SESSION: Uuid = Uuid::from_u128(42);
const MACHINE: Uuid = Uuid::from_u128(44);
const PROJECT: Uuid = Uuid::from_u128(45);
const REMOTE_MACHINE: Uuid = Uuid::from_u128(47);
const OTHER_PROJECT: Uuid = Uuid::from_u128(48);
/// Open and owned, in the session's project.
const OWNED: Uuid = Uuid::from_u128(0xb1d0_0001 << 96 | 1);
/// Open and owned, in another project.
const FOREIGN: Uuid = Uuid::from_u128(0xb1d0_0002 << 96 | 2);
/// Closed while owned, in the session's project.
const CLOSED: Uuid = Uuid::from_u128(0xb1d0_0003 << 96 | 3);
const WAIT: Duration = Duration::from_secs(10);

/// The database's connections: the merge's own, the ones that hold fixture locks, and the ones
/// that seed, read and watch.
struct Fixture {
    subject: Pool,
    holders: Pool,
    reads: Pool,
    url: String,
}

/// A backend waits on a lock the backend `pid` holds.
fn blocked_by(pid: i32) -> String {
    format!(
        "SELECT EXISTS (SELECT 1 FROM pg_locks \
         WHERE NOT granted AND {pid} = ANY(pg_blocking_pids(pid)))"
    )
}

/// The backend `pid` waits on another backend's lock.
fn is_blocked(pid: i32) -> String {
    format!("SELECT cardinality(pg_blocking_pids({pid})) > 0")
}

/// A backend waits on the session's variable lock.
fn waits_for_variables() -> String {
    WAITING_FOR_VARIABLES.replace("$1", &format!("'{}'", variable_key()))
}

fn lock_variables(function: &str) -> String {
    format!("SELECT {function}(hashtext('{}'))", variable_key())
}

fn stored_claims() -> Value {
    json!({"fixture_claim_note": "original"})
}

/// Seed the session's owned, foreign and closed tasks over `seed_step_fixture`, the second
/// machine and project, and the stored variables.
async fn seed(reads: &Pool, stored: &Value) {
    let values = format!(
        "INSERT INTO machines (id, hostname, owner_user_id) \
         SELECT '{REMOTE_MACHINE}', 'binding-remote', owner_user_id FROM machines \
         WHERE id = '{MACHINE}'; \
         INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'binding-other'); \
         INSERT INTO tasks (id, project_id, title, claimed_by_session_id, closed_at, \
         closed_reason, seq_num) VALUES \
         ('{OWNED}', '{PROJECT}', 'binding fixture', '{SESSION}', NULL, NULL, 401), \
         ('{FOREIGN}', '{OTHER_PROJECT}', 'binding fixture', '{SESSION}', NULL, NULL, 402), \
         ('{CLOSED}', '{PROJECT}', 'binding fixture', '{SESSION}', now(), 'fixture', 403); \
         INSERT INTO session_variables (session_id, variables, updated_at) \
         VALUES ('{SESSION}', '{stored}', CURRENT_TIMESTAMP)"
    );
    let client = reads.get().await.expect("fixture client");
    client
        .batch_execute(&values)
        .await
        .expect("seed the binding fixture");
}

async fn variables(reads: &Pool) -> Value {
    let client = reads.get().await.expect("fixture client");
    let text: String = client
        .query_one(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION.to_string()],
        )
        .await
        .expect("read the stored variables")
        .get(0);
    serde_json::from_str(&text).expect("decode the stored variables")
}

/// The change-set note and the two claim keys a merge projects; absent reads as null.
fn claim_view(variables: &Value) -> Value {
    json!({
        "note": variables["fixture_claim_note"],
        "claimed": variables["claimed_tasks"],
        "task_claimed": variables["task_claimed"],
    })
}

fn owned_view() -> Value {
    json!({"note": "set", "claimed": {OWNED.to_string(): "#401"}, "task_claimed": true})
}

fn note_change() -> Map<String, Value> {
    Map::from_iter([("fixture_claim_note".to_owned(), json!("set"))])
}

fn reconcile(binding: Option<SessionBinding>) -> ClaimMerge {
    ClaimMerge {
        reconcile: true,
        binding,
        ..ClaimMerge::default()
    }
}

fn observed(binding: Option<SessionBinding>) -> ClaimMerge {
    ClaimMerge {
        observed_claim_task_id: Some(OWNED.to_string()),
        binding,
        ..ClaimMerge::default()
    }
}

fn variable_key() -> String {
    advisory_lock_keys(&SessionVariableMutation {
        session_id: SESSION,
    })
    .remove(0)
}

/// Run `body` over a seeded database.
fn with_fixture<T>(stored: Value, body: impl AsyncFnOnce(&Fixture) -> T) -> Option<T> {
    let db = migrated_database()?;
    seed_step_fixture(db.url(), SESSION);
    let fixture = Fixture {
        subject: fixture_pool(db.url()),
        holders: fixture_pool(db.url()),
        reads: fixture_pool(db.url()),
        url: db.url().to_owned(),
    };
    Some(fixture_runtime().block_on(async {
        seed(&fixture.reads, &stored).await;
        body(&fixture).await
    }))
}

/// Merge each case's claims in turn over the stored variables, restoring them between cases.
async fn merge_each(
    fixture: &Fixture,
    cases: Vec<(&'static str, ClaimMerge)>,
) -> Vec<(&'static str, Result<(), DriverError>, Value)> {
    let client = fixture.reads.get().await.expect("fixture client");
    let store = HubDriverStore::new(&fixture.subject);
    let mut seen = Vec::new();
    for (label, claims) in cases {
        client
            .execute(
                "UPDATE session_variables SET variables = $2::text::jsonb \
                 WHERE session_id = $1::text::uuid",
                &[&SESSION.to_string(), &stored_claims().to_string()],
            )
            .await
            .expect("restore the stored variables");
        let merged = store.merge(SESSION, &note_change(), &claims).await;
        seen.push((label, merged, variables(&fixture.reads).await));
    }
    seen
}

fn refused(labels: &[&'static str]) -> Vec<(&'static str, Result<(), DriverError>, Value)> {
    labels
        .iter()
        .map(|label| {
            let error = Err(DriverError::SessionBindingRefused);
            (*label, error, stored_claims())
        })
        .collect()
}

#[test]
fn isolated_claim_merge_refuses_each_mismatched_binding_field() {
    let admitted = || step_binding(SESSION);
    let elsewhere = Uuid::from_u128(99);
    let wrong = [
        (
            "machine",
            SessionBinding {
                machine_id: REMOTE_MACHINE,
                ..admitted()
            },
        ),
        (
            "project",
            SessionBinding {
                project_id: OTHER_PROJECT,
                ..admitted()
            },
        ),
        (
            "source",
            SessionBinding {
                source: "claude".into(),
                ..admitted()
            },
        ),
        (
            "external ID",
            SessionBinding {
                external_id: "binding-other".into(),
                ..admitted()
            },
        ),
        (
            "session",
            SessionBinding {
                session_id: elsewhere,
                ..admitted()
            },
        ),
    ];
    let labels = wrong.each_ref().map(|(label, _)| *label);
    for merge in [reconcile, observed] {
        let cases = wrong
            .iter()
            .map(|(label, binding)| (*label, merge(Some(binding.clone()))))
            .collect();
        let Some(seen) = with_fixture(stored_claims(), async |fixture| {
            merge_each(fixture, cases).await
        }) else {
            return;
        };
        assert_eq!(seen, refused(&labels));
    }
}

// Only a merge that projects claims needs a binding; a plain merge writes its change without one.
#[test]
fn isolated_claim_merge_refuses_a_missing_binding() {
    let cases = vec![
        ("reconcile", reconcile(None)),
        ("observed claim", observed(None)),
        ("plain", ClaimMerge::default()),
    ];
    let Some(seen) = with_fixture(stored_claims(), async |fixture| {
        merge_each(fixture, cases).await
    }) else {
        return;
    };
    let mut expected = refused(&["reconcile", "observed claim"]);
    expected.push(("plain", Ok(()), json!({"fixture_claim_note": "set"})));
    assert_eq!(seen, expected);
}

#[test]
fn isolated_claim_merge_leaves_out_tasks_of_another_project() {
    let stored = json!({
        "fixture_claim_note": "original",
        "claimed_tasks": {FOREIGN.to_string(): "#402", CLOSED.to_string(): "#403"},
        "task_claimed": true,
        "active_task_id": FOREIGN.to_string(),
    });
    let Some(after) = with_fixture(stored, async |fixture| {
        let claims = reconcile(Some(step_binding(SESSION)));
        HubDriverStore::new(&fixture.subject)
            .merge(SESSION, &note_change(), &claims)
            .await
            .expect("merge with the admitted binding");
        variables(&fixture.reads).await
    }) else {
        return;
    };
    assert_eq!(
        (claim_view(&after), &after["active_task_id"]),
        (owned_view(), &Value::Null)
    );
}

// The admitted machine is the session row's, which for a remote hook is not the hub's own.
#[test]
fn isolated_remote_binding_uses_the_admitted_machine() {
    let Some((hub, remote, after)) = with_fixture(stored_claims(), async |fixture| {
        let client = fixture.reads.get().await.expect("fixture client");
        client
            .execute(
                "UPDATE sessions SET machine_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&SESSION.to_string(), &REMOTE_MACHINE.to_string()],
            )
            .await
            .expect("move the session to the remote machine");
        let store = HubDriverStore::new(&fixture.subject).with_machine_id(MACHINE);
        let remote = SessionBinding {
            machine_id: REMOTE_MACHINE,
            ..step_binding(SESSION)
        };
        let on_hub = reconcile(Some(step_binding(SESSION)));
        let on_remote = reconcile(Some(remote));
        (
            store.merge(SESSION, &note_change(), &on_hub).await,
            store.merge(SESSION, &note_change(), &on_remote).await,
            variables(&fixture.reads).await,
        )
    }) else {
        return;
    };
    assert_eq!(
        (hub, remote, claim_view(&after)),
        (
            Err(DriverError::SessionBindingRefused),
            Ok(()),
            owned_view()
        )
    );
}

// `xmin` names the transaction that wrote the row version, so it changes with any write.
#[test]
fn isolated_matching_claim_cache_is_not_written() {
    let stored = json!({"claimed_tasks": {OWNED.to_string(): "#401"}, "task_claimed": true});
    let Some((before, after, kept)) = with_fixture(stored.clone(), async |fixture| {
        let client = fixture.reads.get().await.expect("fixture client");
        let version = async || -> String {
            client
                .query_one(
                    "SELECT xmin::text FROM session_variables WHERE session_id = $1::text::uuid",
                    &[&SESSION.to_string()],
                )
                .await
                .expect("read the row version")
                .get(0)
        };
        let before = version().await;
        let claims = ClaimMerge {
            keep_matching: true,
            ..reconcile(Some(step_binding(SESSION)))
        };
        HubDriverStore::new(&fixture.subject)
            .merge(SESSION, &Map::new(), &claims)
            .await
            .expect("reconcile a matching cache");
        (before, version().await, variables(&fixture.reads).await)
    }) else {
        return;
    };
    assert_eq!((after, kept), (before, stored));
}

// Both caches match the owned claims, so only the keys derived from them are stale. The commit flag
// is cleared only when nothing is owned.
#[test]
fn isolated_generic_reconcile_refreshes_a_matching_cache() {
    let stale = |claimed: Value, task_claimed: bool| {
        json!({
            "claimed_tasks": claimed,
            "task_claimed": task_claimed,
            "active_task_id": CLOSED.to_string(),
            "task_has_commits": true,
            "claimed_task_extra_skills": ["fixture-stale"],
            "claimed_task_requires_tdd": true,
        })
    };
    let owning = stale(json!({OWNED.to_string(): "#401"}), true);
    let Some(seen) = with_fixture(owning, async |fixture| {
        let store = HubDriverStore::new(&fixture.subject);
        let claims = reconcile(Some(step_binding(SESSION)));
        let merged = store.merge(SESSION, &Map::new(), &claims).await;
        let owning = (merged, variables(&fixture.reads).await);
        let client = fixture.reads.get().await.expect("fixture client");
        client
            .batch_execute(&format!(
                "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = '{OWNED}'; \
                 UPDATE session_variables SET variables = '{}' WHERE session_id = '{SESSION}'",
                stale(json!({}), false)
            ))
            .await
            .expect("leave the session without a claim");
        let merged = store.merge(SESSION, &Map::new(), &claims).await;
        [owning, (merged, variables(&fixture.reads).await)]
    }) else {
        return;
    };
    let view = seen.map(|(merged, after)| {
        (
            merged,
            json!({
                "claimed": after["claimed_tasks"],
                "task_claimed": after["task_claimed"],
                "active": after["active_task_id"],
                "commits": after["task_has_commits"],
                "skills": after["claimed_task_extra_skills"],
                "tdd": after["claimed_task_requires_tdd"],
            }),
        )
    });
    let refreshed = |claimed: Value, owns: bool| {
        (
            Ok(()),
            json!({
                "claimed": claimed,
                "task_claimed": owns,
                "active": null,
                "commits": owns,
                "skills": [],
                "tdd": false,
            }),
        )
    };
    assert_eq!(
        view,
        [
            refreshed(json!({OWNED.to_string(): "#401"}), true),
            refreshed(json!({}), false),
        ]
    );
}

/// Poll `subject` while `other` runs to its end, keeping the subject's result if it finishes.
async fn alongside<F: Future, G: Future>(
    subject: &mut Pin<&mut F>,
    finished: &mut Option<F::Output>,
    other: G,
) -> G::Output {
    let mut other = pin!(other);
    loop {
        tokio::select! {
            result = subject.as_mut(), if finished.is_none() => *finished = Some(result),
            output = &mut other => return output,
        }
    }
}

async fn finish<F: Future>(subject: &mut Pin<&mut F>, finished: Option<F::Output>) -> F::Output {
    match finished {
        Some(result) => result,
        None => tokio::time::timeout(WAIT, subject.as_mut())
            .await
            .expect("the merge finishes once nothing blocks it"),
    }
}

/// Poll a boolean lock query until it answers true; false when it does not within `limit`.
async fn becomes_true(fixture: &Fixture, sql: &str, limit: Duration) -> bool {
    let client = fixture.reads.get().await.expect("fixture client");
    tokio::time::timeout(limit, async {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        loop {
            interval.tick().await;
            let row = client.query_one(sql, &[]).await;
            if row.expect("observe the fixture locks").get(0) {
                break;
            }
        }
    })
    .await
    .is_ok()
}

const REBIND: &str =
    "UPDATE sessions SET external_id = 'rebound-fixture' WHERE external_id = 'step-fixture'";

/// Run `subject` until it waits on the session's variable lock, rebind the session row, then let
/// the subject go on.
async fn rebound_in_the_gap<F: Future>(fixture: &Fixture, subject: F) -> F::Output {
    let mut subject = pin!(subject);
    let mut finished = None;
    let holder = fixture.holders.get().await.expect("fixture lock holder");
    holder
        .batch_execute(&lock_variables("pg_advisory_lock"))
        .await
        .expect("hold the variable lock");
    alongside(&mut subject, &mut finished, async {
        assert!(
            becomes_true(fixture, &waits_for_variables(), WAIT).await,
            "the merge reaches the variable lock"
        );
        let rebound = holder.execute(REBIND, &[]).await;
        assert_eq!(rebound.expect("rebind the session row"), 1);
        holder
            .batch_execute(&lock_variables("pg_advisory_unlock"))
            .await
            .expect("release the variable lock");
    })
    .await;
    finish(&mut subject, finished).await
}

#[test]
fn isolated_claim_merge_rechecks_the_binding_after_the_variable_lock() {
    let Some((merged, after)) = with_fixture(stored_claims(), async |fixture| {
        let store = HubDriverStore::new(&fixture.subject);
        let changes = note_change();
        let claims = reconcile(Some(step_binding(SESSION)));
        let merged = rebound_in_the_gap(fixture, store.merge(SESSION, &changes, &claims)).await;
        (merged, variables(&fixture.reads).await)
    }) else {
        return;
    };
    assert_eq!(
        (merged, after),
        (Err(DriverError::SessionBindingRefused), stored_claims())
    );
}

/// What the merge held while it waited, first on the variable lock and then on the session row.
#[derive(Debug, PartialEq)]
struct LockOrder {
    task_locked_before_variables: bool,
    session_free_before_variables: bool,
    waits_for_the_session: bool,
    variables_locked_before_the_session: bool,
}

#[test]
fn isolated_claim_merge_locks_tasks_then_variables_then_the_session() {
    let Some((order, merged)) = with_fixture(stored_claims(), async |fixture| {
        let store = HubDriverStore::new(&fixture.subject);
        let changes = note_change();
        let claims = reconcile(Some(step_binding(SESSION)));
        let mut merge = pin!(store.merge(SESSION, &changes, &claims));
        let mut finished = None;
        let holder = fixture.holders.get().await.expect("fixture lock holder");
        let blocker = fixture.holders.get().await.expect("fixture session holder");
        holder
            .batch_execute(&lock_variables("pg_advisory_lock"))
            .await
            .expect("hold the variable lock");
        let order = alongside(&mut merge, &mut finished, async {
            assert!(
                becomes_true(fixture, &waits_for_variables(), WAIT).await,
                "the merge reaches the variable lock"
            );
            let task = blocker
                .execute(
                    "SELECT 1 FROM tasks WHERE id = $1::text::uuid FOR UPDATE NOWAIT",
                    &[&OWNED.to_string()],
                )
                .await;
            // A share lock conflicts with this one; a foreign key's key-share lock does not.
            blocker.batch_execute("BEGIN").await.expect("begin");
            let session = blocker
                .execute(
                    "SELECT 1 FROM sessions WHERE id = $1::text::uuid \
                     FOR NO KEY UPDATE NOWAIT",
                    &[&SESSION.to_string()],
                )
                .await;
            holder
                .batch_execute(&lock_variables("pg_advisory_unlock"))
                .await
                .expect("release the variable lock");
            let pid = blocker
                .query_one("SELECT pg_backend_pid()", &[])
                .await
                .expect("read the backend pid")
                .get::<_, i32>(0);
            let waits = becomes_true(fixture, &blocked_by(pid), Duration::from_secs(3)).await;
            let free: bool = holder
                .query_one(&lock_variables("pg_try_advisory_lock"), &[])
                .await
                .expect("probe the variable lock")
                .get(0);
            if free {
                holder
                    .batch_execute(&lock_variables("pg_advisory_unlock"))
                    .await
                    .expect("release the variable lock");
            }
            blocker.batch_execute("ROLLBACK").await.expect("roll back");
            LockOrder {
                task_locked_before_variables: task.is_err(),
                session_free_before_variables: session.is_ok(),
                waits_for_the_session: waits,
                variables_locked_before_the_session: !free,
            }
        })
        .await;
        (order, finish(&mut merge, finished).await)
    }) else {
        return;
    };
    let expected = LockOrder {
        task_locked_before_variables: true,
        session_free_before_variables: true,
        waits_for_the_session: true,
        variables_locked_before_the_session: true,
    };
    assert_eq!((order, merged), (expected, Ok(())));
}

/// What one merge did around a deadlock that it lost.
#[derive(Debug, PartialEq)]
struct Deadlocked {
    /// The claim view when the other transaction got the merge's task row: unchanged, because
    /// the merge's first attempt had rolled back.
    after_the_first_attempt: Value,
    /// The second attempt waited on that transaction's task row lock.
    second_attempt_waited: bool,
    merged: Result<(), DriverError>,
    stored: Value,
    /// Committed writes to the session's variables.
    writes: i64,
}

/// Make the merge lose a deadlock to a transaction that holds the session row and wants the
/// task row, then run `before_commit` in that transaction before the second attempt may go on.
/// The other transaction's own deadlock timer is out of reach, so only the merge can lose.
fn merge_through_a_deadlock(before_commit: &str) -> Option<Deadlocked> {
    with_fixture(stored_claims(), async |fixture| {
        let store = HubDriverStore::new(&fixture.subject);
        let changes = note_change();
        let claims = reconcile(Some(step_binding(SESSION)));
        let holder = fixture.holders.get().await.expect("fixture lock holder");
        let blocker = fixture
            .holders
            .get()
            .await
            .expect("fixture deadlock winner");
        // A trigger cannot see an attempt that rolled back: its row goes with it.
        holder
            .batch_execute(
                "RESET ROLE; \
                 CREATE TABLE binding_writes (n bigserial PRIMARY KEY); \
                 CREATE FUNCTION binding_write() RETURNS trigger LANGUAGE plpgsql \
                 SECURITY DEFINER AS $$ BEGIN \
                 INSERT INTO public.binding_writes DEFAULT VALUES; RETURN NULL; END $$; \
                 CREATE TRIGGER binding_write AFTER INSERT OR UPDATE ON session_variables \
                 FOR EACH ROW EXECUTE FUNCTION binding_write()",
            )
            .await
            .expect("count the committed writes");
        // Only the login role may set the deadlock timeout.
        blocker
            .batch_execute("RESET ROLE; BEGIN; SET LOCAL deadlock_timeout = '10min'")
            .await
            .expect("open the winning transaction");
        blocker
            .execute(
                "SELECT 1 FROM sessions WHERE id = $1::text::uuid FOR UPDATE",
                &[&SESSION.to_string()],
            )
            .await
            .expect("hold the session row");
        let blocker_pid = blocker
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("read the backend pid")
            .get::<_, i32>(0);
        holder
            .batch_execute(&lock_variables("pg_advisory_lock"))
            .await
            .expect("hold the variable lock");

        let mut merge = pin!(store.merge(SESSION, &changes, &claims));
        let mut finished = None;
        let (after_the_first_attempt, second_attempt_waited) =
            alongside(&mut merge, &mut finished, async {
                assert!(
                    becomes_true(fixture, &waits_for_variables(), WAIT).await,
                    "the merge reaches the variable lock"
                );
                let owned = OWNED.to_string();
                let mut task_row = pin!(async {
                    blocker
                        .execute(
                            "SELECT 1 FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
                            &[&owned],
                        )
                        .await
                });
                let blocked = is_blocked(blocker_pid);
                tokio::select! {
                    locked = &mut task_row => panic!("the merge holds no task row: {locked:?}"),
                    waits = becomes_true(fixture, &blocked, WAIT) => {
                        assert!(waits, "the other transaction waits on the merge");
                    }
                }
                holder
                    .batch_execute(&lock_variables("pg_advisory_unlock"))
                    .await
                    .expect("release the variable lock");
                tokio::time::timeout(WAIT, task_row)
                    .await
                    .expect("the merge gives up its task row")
                    .expect("lock the task row");
                let between = claim_view(&variables(&fixture.reads).await);
                let waited =
                    becomes_true(fixture, &blocked_by(blocker_pid), Duration::from_secs(3)).await;
                blocker
                    .batch_execute(&format!("{before_commit}; COMMIT"))
                    .await
                    .expect("commit the winning transaction");
                (between, waited)
            })
            .await;
        let merged = finish(&mut merge, finished).await;
        let writes = holder
            .query_one("SELECT count(*) FROM binding_writes", &[])
            .await
            .expect("count the committed writes")
            .get(0);
        Deadlocked {
            after_the_first_attempt,
            second_attempt_waited,
            merged,
            stored: claim_view(&variables(&fixture.reads).await),
            writes,
        }
    })
}

#[test]
fn isolated_claim_merge_retries_once_after_a_deadlock() {
    let Some(seen) = merge_through_a_deadlock("SELECT 1") else {
        return;
    };
    assert_eq!(
        seen,
        Deadlocked {
            after_the_first_attempt: claim_view(&stored_claims()),
            second_attempt_waited: true,
            merged: Ok(()),
            stored: owned_view(),
            writes: 1,
        }
    );
}

#[test]
fn isolated_claim_merge_refuses_a_session_rebound_before_the_retry() {
    let Some(seen) = merge_through_a_deadlock(REBIND) else {
        return;
    };
    assert_eq!(
        seen,
        Deadlocked {
            after_the_first_attempt: claim_view(&stored_claims()),
            second_attempt_waited: true,
            merged: Err(DriverError::SessionBindingRefused),
            stored: claim_view(&stored_claims()),
            writes: 0,
        }
    );
}

/// The standard note pass, reporting a claim of `OWNED` when `claims` is set.
struct NotePass {
    note: ObserveNote,
    claims: bool,
}

impl DriverLifecycle for NotePass {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let mut outcome = self.note.run(context, pass).await?;
            outcome.observed_claim_task_id = self.claims.then(|| OWNED.to_string());
            Ok(outcome)
        })
    }
}

/// One hub-backed pass that changes `fixture_seen`: the event, and whether it observes a claim.
#[derive(Clone, Copy)]
enum Pass {
    Start,
    Stop,
    ObservedClaim,
}

/// Run one pass under `binding` and `project` and return its eager changes, rebinding the
/// session row in the gap when `rebind` is set.
async fn run_pass(
    fixture: &Fixture,
    pass: Pass,
    binding: Option<SessionBinding>,
    project: PassProject,
    rebind: bool,
) -> Result<Map<String, Value>, DriverError> {
    let probe = Arc::new(Probe::default());
    let lifecycle = NotePass {
        note: ObserveNote::standard(probe.clone()),
        claims: matches!(pass, Pass::ObservedClaim),
    };
    let driver = subject_with_store(
        vec![note_row()],
        probe,
        Arc::new(lifecycle),
        HubDriverStore::new(&fixture.subject),
    );
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    hook.event_type = match pass {
        Pass::Start => HookEventType::SessionStart,
        Pass::Stop => HookEventType::Stop,
        Pass::ObservedClaim => HookEventType::AfterTool,
    };
    let mut admission = Admission(0);
    let mut delivery = input(&mut hook, Some(SESSION), &classes, &mut admission);
    delivery.session_binding = binding;
    delivery.project = project;
    let evaluated = if rebind {
        rebound_in_the_gap(fixture, driver.evaluate(delivery)).await
    } else {
        driver.evaluate(delivery).await
    };
    evaluated.map(|outcome| outcome.eager_changes)
}

/// What a refused pass leaves: the stored claims and the mark of the loaded variable defaults,
/// which comes before any refusal.
fn claims_after_a_refused_pass() -> Value {
    json!({"fixture_claim_note": "original", "_variable_defaults_loaded": true})
}

/// The pass answers the scoped error and leaves the claims alone for a missing binding, a
/// binding to another row, and a row rebound while the merge waits.
fn assert_refused_pass_stores_nothing(pass: Pass) {
    let other = SessionBinding {
        external_id: "binding-other".into(),
        ..step_binding(SESSION)
    };
    let cases = [
        ("missing", None, false),
        ("mismatched", Some(other), false),
        ("rebound", Some(step_binding(SESSION)), true),
    ];
    for (label, binding, rebind) in cases {
        let Some(seen) = with_fixture(stored_claims(), async |fixture| {
            let project = PassProject::GlobalOnly;
            let result = run_pass(fixture, pass, binding, project, rebind).await;
            (result, variables(&fixture.reads).await)
        }) else {
            return;
        };
        let expected = (
            Err(DriverError::SessionBindingRefused),
            claims_after_a_refused_pass(),
        );
        assert_eq!(seen, expected, "{label}");
    }
}

// The generic pipeline passes a start without a binding, so its claim merge is refused.
#[test]
fn isolated_generic_session_start_is_refused_without_a_binding() {
    let Some(seen) = with_fixture(stored_claims(), async |fixture| {
        let project = PassProject::GlobalOnly;
        let result = run_pass(fixture, Pass::Start, None, project, false).await;
        (result, variables(&fixture.reads).await)
    }) else {
        return;
    };
    let expected = (
        Err(DriverError::SessionBindingRefused),
        claims_after_a_refused_pass(),
    );
    assert_eq!(seen, expected);
}

#[test]
fn isolated_stop_with_a_refused_binding_stores_no_eager_change() {
    assert_refused_pass_stores_nothing(Pass::Stop);
}

#[test]
fn isolated_observed_claim_with_a_refused_binding_stores_no_eager_change() {
    assert_refused_pass_stores_nothing(Pass::ObservedClaim);
}

// The binding names the session row's project; the delivery's project only scopes the rules.
#[test]
fn isolated_stop_merges_when_the_delivery_is_in_another_project() {
    let Some((result, after)) = with_fixture(stored_claims(), async |fixture| {
        let project = PassProject::Project(OTHER_PROJECT);
        let binding = Some(step_binding(SESSION));
        let result = run_pass(fixture, Pass::Stop, binding, project, false).await;
        (result, variables(&fixture.reads).await)
    }) else {
        return;
    };
    assert_eq!(
        result.map(|changes| changes.get("fixture_seen").cloned()),
        Ok(Some(json!(true)))
    );
    assert_eq!(
        (&after["fixture_seen"], &after["claimed_tasks"]),
        (&json!(true), &json!({OWNED.to_string(): "#401"}))
    );
}

/// A SessionStart-style repair bounded by `cutoff`, over the note change so it would write.
fn bounded(cutoff: Instant) -> ClaimMerge {
    ClaimMerge {
        keep_matching: true,
        deadline: Some(cutoff),
        ..reconcile(Some(step_binding(SESSION)))
    }
}

/// The fixture rows a holder locks in a transaction it keeps open.
const TASK_ROW: &str = "SELECT 1 FROM tasks WHERE id = $1::text::uuid FOR UPDATE";
const SESSION_ROW: &str = "SELECT 1 FROM sessions WHERE id = $1::text::uuid FOR UPDATE";

/// A task id no row has, so no merge covers it until it is in the merge's own claim set.
const GHOST: Uuid = Uuid::from_u128(0xb1d0_0009 << 96 | 9);

fn ghost_claims() -> Value {
    json!({"fixture_claim_note": "original", "claimed_tasks": {GHOST.to_string(): "#409"}})
}

/// A pool of `name` whose first slot stays taken by the returned client, so it lends one.
async fn one_lendable(url: &str, name: &str) -> (Pool, impl Sized) {
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: name.into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )
    .expect("build the subject pool");
    let kept = pool.get().await.expect("take a slot");
    (pool, kept)
}

/// Poll until exactly one future waits on `pool`; false when that does not happen in `WAIT`.
async fn one_waits(pool: &Pool) -> bool {
    tokio::time::timeout(WAIT, async {
        while pool.status().waiting != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

/// Make the merge's first attempt miss GHOST, and hand its connection to another caller.
///
/// The variable lock is held until the merge waits on it, past its task-row lock. GHOST is then
/// stored, so the attempt finds a claim it does not cover and loops back. A competitor queues
/// on the pool before the lock is released, so the connection the attempt returns goes to the
/// competitor. Returns the competitor's client and whether the merge then queued its retry
/// checkout behind it.
async fn retry_behind_a_competitor(
    fixture: &Fixture,
    subject: &Pool,
    release: impl Future<Output = ()>,
) -> (impl Sized, bool) {
    assert!(
        becomes_true(fixture, &waits_for_variables(), WAIT).await,
        "the merge reaches the variable lock"
    );
    let reads = fixture.reads.get().await.expect("fixture client");
    reads
        .execute(
            "UPDATE session_variables SET variables = $2::text::jsonb \
             WHERE session_id = $1::text::uuid",
            &[&SESSION.to_string(), &ghost_claims().to_string()],
        )
        .await
        .expect("store the ghost claim");
    let mut competitor = pin!(subject.get());
    tokio::select! {
        taken = &mut competitor => panic!("the merge holds no connection: {}", taken.is_ok()),
        queued = one_waits(subject) => assert!(queued, "the competitor queues on the pool"),
    }
    release.await;
    let taken = tokio::time::timeout(WAIT, competitor)
        .await
        .expect("the first attempt returns its connection")
        .expect("take the returned connection");
    (taken, one_waits(subject).await)
}

// The first attempt misses a claim, and its retry's checkout waits until after the cutoff. The
// retry must end at the cutoff and write nothing.
#[test]
fn isolated_bounded_merge_refuses_a_retry_checkout_past_its_cutoff() {
    let Some((seen, elapsed)) = with_fixture(stored_claims(), async |fixture| {
        let (subject, kept) = one_lendable(&fixture.url, "gobby-gdaemon-claim-retry").await;
        let holder = fixture.holders.get().await.expect("fixture lock holder");
        holder
            .batch_execute(&lock_variables("pg_advisory_lock"))
            .await
            .expect("hold the variable lock");
        let started = Instant::now();
        let cutoff = started + Duration::from_secs(2);
        let store = HubDriverStore::new(&subject);
        let changes = note_change();
        let claims = bounded(cutoff);
        let mut merge = pin!(async {
            let merged = tokio::time::timeout(WAIT, store.merge(SESSION, &changes, &claims)).await;
            (merged.ok(), started.elapsed())
        });
        let mut finished = None;
        let retried = alongside(&mut merge, &mut finished, async {
            let unlock = async {
                holder
                    .batch_execute(&lock_variables("pg_advisory_unlock"))
                    .await
                    .expect("release the variable lock");
            };
            let (taken, retried) = retry_behind_a_competitor(fixture, &subject, unlock).await;
            let until = tokio::time::Instant::from_std(cutoff);
            tokio::time::sleep_until(until + Duration::from_millis(500)).await;
            drop(taken);
            retried
        })
        .await;
        let (merged, elapsed) = finish(&mut merge, finished).await;
        drop(kept);
        (
            (
                merged,
                retried,
                claim_view(&variables(&fixture.reads).await),
            ),
            elapsed,
        )
    }) else {
        return;
    };
    assert_eq!(
        seen,
        (
            Some(Err(DriverError::DeadlineExceeded)),
            true,
            claim_view(&ghost_claims())
        )
    );
    assert!(elapsed < Duration::from_millis(2250), "{elapsed:?}");
}

// The retry's checkout comes back 600 ms before the cutoff, and the variable lock is held past
// it. The retry's bound must be measured after its checkout: one measured before it keeps the
// abandoned backend waiting more than a second past the cutoff.
#[test]
fn isolated_bounded_merge_measures_its_retry_bound_after_the_checkout() {
    let name = "gobby-gdaemon-claim-cutoff";
    let Some(seen) = with_fixture(stored_claims(), async |fixture| {
        let (subject, kept) = one_lendable(&fixture.url, name).await;
        let holder = fixture.holders.get().await.expect("fixture lock holder");
        holder
            .batch_execute(&lock_variables("pg_advisory_lock"))
            .await
            .expect("hold the variable lock");
        let holder_pid = holder
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("read the backend pid")
            .get::<_, i32>(0);
        let cutoff = Instant::now() + Duration::from_secs(2);
        let until = tokio::time::Instant::from_std(cutoff);
        let store = HubDriverStore::new(&subject);
        let changes = note_change();
        let claims = bounded(cutoff);
        let mut merge = pin!(tokio::time::timeout_at(
            until + Duration::from_millis(250),
            store.merge(SESSION, &changes, &claims),
        ));
        let mut finished = None;
        let retried = alongside(&mut merge, &mut finished, async {
            let unlock = async {
                holder
                    .batch_execute(&lock_variables("pg_advisory_unlock"))
                    .await
                    .expect("release the variable lock");
            };
            let (taken, retried) = retry_behind_a_competitor(fixture, &subject, unlock).await;
            // The first attempt has committed, so its transaction lock is gone.
            holder
                .batch_execute(&lock_variables("pg_advisory_lock"))
                .await
                .expect("hold the variable lock again");
            tokio::time::sleep_until(until - Duration::from_millis(600)).await;
            drop(taken);
            retried
        })
        .await;
        let merged = match finished {
            Some(merged) => merged,
            None => merge.as_mut().await,
        };
        tokio::time::sleep_until(until + Duration::from_millis(250)).await;
        let release = until + Duration::from_secs(3);
        let still_blocked = becomes_true(
            fixture,
            &blocked_by(holder_pid),
            release.saturating_duration_since(tokio::time::Instant::now()),
        )
        .await;
        tokio::time::sleep_until(release).await;
        holder
            .batch_execute(&lock_variables("pg_advisory_unlock"))
            .await
            .expect("release the variable lock");
        drop(kept);
        (
            merged.ok(),
            retried,
            still_blocked,
            claim_view(&variables(&fixture.reads).await),
        )
    }) else {
        return;
    };
    assert_eq!(
        seen,
        (
            Some(Err(DriverError::DeadlineExceeded)),
            true,
            false,
            claim_view(&ghost_claims())
        )
    );
}

// The task row frees at 1 s and the session row at 2.5 s, so each wait fits its own bound but
// the locks are all held only after the 2 s cutoff: nothing may be written then.
#[test]
fn isolated_bounded_merge_rechecks_its_cutoff_before_the_write() {
    let Some(seen) = with_fixture(stored_claims(), async |fixture| {
        let task_holder = fixture.holders.get().await.expect("fixture task holder");
        let session_holder = fixture.holders.get().await.expect("fixture session holder");
        task_holder.batch_execute("BEGIN").await.expect("begin");
        task_holder
            .execute(TASK_ROW, &[&OWNED.to_string()])
            .await
            .expect("hold the task row");
        session_holder.batch_execute("BEGIN").await.expect("begin");
        session_holder
            .execute(SESSION_ROW, &[&SESSION.to_string()])
            .await
            .expect("hold the session row");
        let started = Instant::now();
        let store = HubDriverStore::new(&fixture.subject);
        let changes = note_change();
        let claims = bounded(started + Duration::from_secs(2));
        let until = tokio::time::Instant::from_std(started);
        let (merged, (), ()) = tokio::join!(
            tokio::time::timeout(WAIT, store.merge(SESSION, &changes, &claims)),
            async {
                tokio::time::sleep_until(until + Duration::from_secs(1)).await;
                task_holder
                    .batch_execute("ROLLBACK")
                    .await
                    .expect("roll back");
            },
            async {
                tokio::time::sleep_until(until + Duration::from_millis(2500)).await;
                session_holder
                    .batch_execute("ROLLBACK")
                    .await
                    .expect("roll back");
            },
        );
        (merged.ok(), claim_view(&variables(&fixture.reads).await))
    }) else {
        return;
    };
    assert_eq!(
        seen,
        (
            Some(Err(DriverError::DeadlineExceeded)),
            claim_view(&stored_claims())
        )
    );
}

// Every connection is taken until a second after the cutoff. A bounded merge must still return
// by its cutoff: nothing before its first attempt may wait on the pool.
#[test]
fn isolated_bounded_merge_returns_by_its_cutoff_while_the_pool_is_busy() {
    let Some((merged, elapsed, stored)) = with_fixture(stored_claims(), async |fixture| {
        let taken = (
            fixture.subject.get().await.expect("take a slot"),
            fixture.subject.get().await.expect("take a slot"),
        );
        let store = HubDriverStore::new(&fixture.subject);
        let changes = note_change();
        let started = Instant::now();
        let claims = bounded(started + Duration::from_millis(300));
        let (merged, elapsed, ()) = {
            let ((merged, elapsed), ()) = tokio::join!(
                async {
                    let merged =
                        tokio::time::timeout(WAIT, store.merge(SESSION, &changes, &claims)).await;
                    (merged.ok(), started.elapsed())
                },
                async {
                    tokio::time::sleep(Duration::from_millis(1300)).await;
                    drop(taken);
                },
            );
            (merged, elapsed, ())
        };
        (
            merged,
            elapsed,
            claim_view(&variables(&fixture.reads).await),
        )
    }) else {
        return;
    };
    assert_eq!(
        (merged, stored),
        (
            Some(Err(DriverError::DeadlineExceeded)),
            claim_view(&stored_claims())
        )
    );
    assert!(elapsed < Duration::from_millis(550), "{elapsed:?}");
}

// The variable lock frees 300 ms before the cutoff and the session row only long after it. A
// later lock must be bounded by the time left when it starts: a bound measured once, at the
// first statement, keeps the backend waiting on the session row, with the task rows locked,
// well past the cutoff. The merge must be seen waiting on the session row's holder, so a
// release delayed past the cutoff cannot pass without the later lock being exercised.
#[test]
fn isolated_bounded_merge_bounds_each_later_lock_by_its_cutoff() {
    let name = "gobby-gdaemon-claim-locks";
    let Some(seen) = with_fixture(stored_claims(), async |fixture| {
        let (subject, kept) = one_lendable(&fixture.url, name).await;
        let holder = fixture.holders.get().await.expect("fixture lock holder");
        let session_holder = fixture.holders.get().await.expect("fixture session holder");
        holder
            .batch_execute(&lock_variables("pg_advisory_lock"))
            .await
            .expect("hold the variable lock");
        session_holder.batch_execute("BEGIN").await.expect("begin");
        session_holder
            .execute(SESSION_ROW, &[&SESSION.to_string()])
            .await
            .expect("hold the session row");
        let session_pid = session_holder
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("read the backend pid")
            .get::<_, i32>(0);
        let cutoff = Instant::now() + Duration::from_secs(2);
        let until = tokio::time::Instant::from_std(cutoff);
        let store = HubDriverStore::new(&subject);
        let changes = note_change();
        let claims = bounded(cutoff);
        let mut merge = pin!(tokio::time::timeout_at(
            until + Duration::from_millis(250),
            store.merge(SESSION, &changes, &claims),
        ));
        let mut finished = None;
        let session_waited = alongside(&mut merge, &mut finished, async {
            assert!(
                becomes_true(fixture, &waits_for_variables(), WAIT).await,
                "the merge reaches the variable lock"
            );
            tokio::time::sleep_until(until - Duration::from_millis(300)).await;
            holder
                .batch_execute(&lock_variables("pg_advisory_unlock"))
                .await
                .expect("release the variable lock");
            becomes_true(fixture, &blocked_by(session_pid), WAIT).await
        })
        .await;
        let merged = match finished {
            Some(merged) => merged,
            None => merge.as_mut().await,
        };
        tokio::time::sleep_until(until + Duration::from_millis(250)).await;
        let release = until + Duration::from_secs(3);
        let still_blocked = becomes_true(
            fixture,
            &blocked_by(session_pid),
            release.saturating_duration_since(tokio::time::Instant::now()),
        )
        .await;
        tokio::time::sleep_until(release).await;
        session_holder
            .batch_execute("ROLLBACK")
            .await
            .expect("roll back");
        drop(kept);
        (
            merged.ok(),
            session_waited,
            still_blocked,
            claim_view(&variables(&fixture.reads).await),
        )
    }) else {
        return;
    };
    assert_eq!(
        seen,
        (
            Some(Err(DriverError::DeadlineExceeded)),
            true,
            false,
            claim_view(&stored_claims())
        )
    );
}

/// The stored variables row, locked by a writer that does not take the variable lock.
const VARIABLES_ROW: &str =
    "SELECT 1 FROM session_variables WHERE session_id = $1::text::uuid FOR UPDATE";

// The variable lock holds every statement until 1 s, so the write's check passes before the
// cutoff, and the write then waits on the variables row until 500 ms after it. Nothing may be
// written, and from 250 ms after the cutoff nothing may still wait on that row.
#[test]
fn isolated_bounded_merge_writes_nothing_once_its_write_waits_past_the_cutoff() {
    let Some(seen) = with_fixture(stored_claims(), async |fixture| {
        let (subject, kept) = one_lendable(&fixture.url, "gobby-gdaemon-claim-write").await;
        let holder = fixture.holders.get().await.expect("fixture lock holder");
        let row_holder = fixture.holders.get().await.expect("fixture row holder");
        holder
            .batch_execute(&lock_variables("pg_advisory_lock"))
            .await
            .expect("hold the variable lock");
        row_holder.batch_execute("BEGIN").await.expect("begin");
        row_holder
            .execute(VARIABLES_ROW, &[&SESSION.to_string()])
            .await
            .expect("hold the variables row");
        let row_pid = row_holder
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("read the backend pid")
            .get::<_, i32>(0);
        let started = Instant::now();
        let cutoff = started + Duration::from_secs(2);
        let until = tokio::time::Instant::from_std(cutoff);
        let store = HubDriverStore::new(&subject);
        let changes = note_change();
        let claims = bounded(cutoff);
        let mut merge = pin!(tokio::time::timeout(
            WAIT,
            store.merge(SESSION, &changes, &claims)
        ));
        let mut finished = None;
        let (write_waited, waits_after_cutoff) = alongside(&mut merge, &mut finished, async {
            assert!(
                becomes_true(fixture, &waits_for_variables(), WAIT).await,
                "the merge reaches the variable lock"
            );
            let start = tokio::time::Instant::from_std(started);
            tokio::time::sleep_until(start + Duration::from_secs(1)).await;
            holder
                .batch_execute(&lock_variables("pg_advisory_unlock"))
                .await
                .expect("release the variable lock");
            let waited = becomes_true(fixture, &blocked_by(row_pid), WAIT).await;
            tokio::time::sleep_until(until + Duration::from_millis(250)).await;
            let after =
                becomes_true(fixture, &blocked_by(row_pid), Duration::from_millis(250)).await;
            row_holder
                .batch_execute("COMMIT")
                .await
                .expect("release the variables row");
            (waited, after)
        })
        .await;
        let merged = finish(&mut merge, finished).await;
        drop(kept);
        (
            merged.ok(),
            write_waited,
            waits_after_cutoff,
            claim_view(&variables(&fixture.reads).await),
        )
    }) else {
        return;
    };
    assert_eq!(
        seen,
        (
            Some(Err(DriverError::DeadlineExceeded)),
            true,
            false,
            claim_view(&stored_claims())
        )
    );
}

// The tasks table is locked until a second after the cutoff, and the merge runs on a new
// connection, so its first statement is parsed cold and the parse itself waits on the table.
// The server must end that wait by the cutoff: from 250 ms after it, nothing may still wait on
// the table's holder.
#[test]
fn isolated_bounded_merge_bounds_a_cold_prepare_by_its_cutoff() {
    let Some(seen) = with_fixture(stored_claims(), async |fixture| {
        let (subject, kept) = one_lendable(&fixture.url, "gobby-gdaemon-claim-parse").await;
        let holder = fixture.holders.get().await.expect("fixture table holder");
        holder
            .batch_execute("BEGIN; LOCK TABLE tasks IN ACCESS EXCLUSIVE MODE")
            .await
            .expect("hold the tasks table");
        let holder_pid = holder
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .expect("read the backend pid")
            .get::<_, i32>(0);
        let cutoff = Instant::now() + Duration::from_secs(2);
        let until = tokio::time::Instant::from_std(cutoff);
        let store = HubDriverStore::new(&subject);
        let changes = note_change();
        let claims = bounded(cutoff);
        let mut merge = pin!(tokio::time::timeout_at(
            until + Duration::from_millis(250),
            store.merge(SESSION, &changes, &claims),
        ));
        let mut finished = None;
        let parse_waited = alongside(&mut merge, &mut finished, async {
            becomes_true(fixture, &blocked_by(holder_pid), WAIT).await
        })
        .await;
        let merged = match finished {
            Some(merged) => merged,
            None => merge.as_mut().await,
        };
        tokio::time::sleep_until(until + Duration::from_millis(250)).await;
        let release = until + Duration::from_secs(1);
        let still_blocked = becomes_true(
            fixture,
            &blocked_by(holder_pid),
            release.saturating_duration_since(tokio::time::Instant::now()),
        )
        .await;
        tokio::time::sleep_until(release).await;
        holder.batch_execute("ROLLBACK").await.expect("roll back");
        drop(kept);
        (
            merged.ok(),
            parse_waited,
            still_blocked,
            claim_view(&variables(&fixture.reads).await),
        )
    }) else {
        return;
    };
    assert_eq!(
        seen,
        (
            Some(Err(DriverError::DeadlineExceeded)),
            true,
            false,
            claim_view(&stored_claims())
        )
    );
}
