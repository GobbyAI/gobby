//! Red 3300: the evaluation await holds no transaction, row lock or pool slot.
//!
//! The close captures its inputs in a short transaction, awaits the evaluator with only a
//! close-only per-task mutex held, then rechecks every input it evaluated, at a locked final
//! recapture, before it writes. Any change refuses `Stale` with nothing written. These tests
//! write through the fixture's own connection while an evaluation is pending, which is a real
//! second PostgreSQL session, and run a competing close through the same pool.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_tasks::close::{CloseRefusal, Closed, close_task};
use gobby_tasks::closure::{ClosureEvaluator, ClosureSnapshot};
use serde_json::Value;
use tokio::sync::Notify;
use tokio_postgres::Client;

use super::support::{BLOCKER, CHILD, ROOT};
use super::{
    CALLER, OPERATOR, Outcome, Result, Scripted, WRITE_APP, allow, closed, request, seed_rules,
    task_id, with_close_database,
};

/// The longest a writer or a competing close may wait during an evaluation. Today's close holds
/// its row and table locks across the await, so an unbounded wait would hang the test instead
/// of failing it. Nothing they touch is held under the fix, so 200 ms only ever ends a wait on
/// a lock that should not exist.
const RACE_BOUND: Duration = Duration::from_millis(200);
const LOCK_TIMEOUT: &str = "SET lock_timeout = '200ms'";

/// What a gated evaluation does on its `at`-th call, before it allows.
enum During {
    /// One statement on the second connection, bounded by `RACE_BOUND`.
    Write(String),
    /// A second close of the same task through the same pool, bounded by `RACE_BOUND`.
    CompetingClose,
    /// Reads the pool and the server for a held checkout or an open transaction.
    Probe,
}

#[derive(Debug, PartialEq)]
pub(super) enum Seen {
    /// Rows the statement changed, or the SQLSTATE that refused it.
    Write(std::result::Result<u64, String>),
    /// The competing close's refusal code, `None` when it did not answer within the bound,
    /// and how many evaluations it ran.
    Competing {
        answered: Option<std::result::Result<(), String>>,
        evaluations: usize,
    },
    Probe {
        checked_out: usize,
        open_transactions: i64,
    },
}

/// An evaluator that allows every task and acts once, during its `at`-th evaluation.
pub(super) struct Gated<'a> {
    client: &'a Client,
    pool: &'a Pool,
    at: usize,
    during: During,
    calls: Mutex<Vec<String>>,
    seen: Mutex<Option<Seen>>,
}

impl<'a> Gated<'a> {
    fn new(client: &'a Client, pool: &'a Pool, at: usize, during: During) -> Self {
        Self {
            client,
            pool,
            at,
            during,
            calls: Mutex::new(Vec::new()),
            seen: Mutex::new(None),
        }
    }

    pub(super) fn write(client: &'a Client, pool: &'a Pool, at: usize, sql: String) -> Self {
        Self::new(client, pool, at, During::Write(sql))
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub(super) fn seen(&self) -> Option<Seen> {
        self.seen.lock().unwrap().take()
    }

    async fn act(&self, snapshot: &ClosureSnapshot) -> Seen {
        match &self.during {
            During::Write(sql) => Seen::Write(bounded_write(self.client, sql).await),
            During::CompetingClose => {
                let competitor = Scripted::allowing();
                let close = request(task_id(snapshot), Some(CALLER));
                let answered =
                    tokio::time::timeout(RACE_BOUND, close_task(self.pool, &close, &competitor))
                        .await
                        .ok()
                        .map(|outcome| outcome.map(|_| ()).map_err(|refusal| code(&refusal)));
                Seen::Competing {
                    answered,
                    evaluations: competitor.evaluated().len(),
                }
            }
            During::Probe => {
                let status = self.pool.status();
                let open_transactions = self
                    .client
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database()
                           AND application_name = $1 AND xact_start IS NOT NULL",
                        &[&WRITE_APP],
                    )
                    .await
                    .map_or(-1, |row| row.get(0));
                Seen::Probe {
                    checked_out: status.size - status.available,
                    open_transactions,
                }
            }
        }
    }
}

impl ClosureEvaluator for Gated<'_> {
    fn evaluate<'b>(
        &'b self,
        snapshot: &'b ClosureSnapshot,
        _agent: &'b Value,
        _rules: &'b [Value],
    ) -> BoxFut<'b, Outcome> {
        Box::pin(async move {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(task_id(snapshot).to_owned());
                calls.len()
            };
            if call == self.at {
                let seen = self.act(snapshot).await;
                *self.seen.lock().unwrap() = Some(seen);
            }
            Ok(allow(snapshot))
        })
    }
}

/// Signals that its evaluation began, then never answers, so the close can be cancelled
/// inside its evaluation.
#[derive(Default)]
struct Pending {
    entered: Notify,
}

impl ClosureEvaluator for Pending {
    fn evaluate<'b>(
        &'b self,
        _snapshot: &'b ClosureSnapshot,
        _agent: &'b Value,
        _rules: &'b [Value],
    ) -> BoxFut<'b, Outcome> {
        self.entered.notify_one();
        Box::pin(std::future::pending())
    }
}

/// Panics during its evaluation.
struct Panicking;

impl ClosureEvaluator for Panicking {
    fn evaluate<'b>(
        &'b self,
        _snapshot: &'b ClosureSnapshot,
        _agent: &'b Value,
        _rules: &'b [Value],
    ) -> BoxFut<'b, Outcome> {
        Box::pin(panics())
    }
}

async fn panics() -> Outcome {
    panic!("synthetic evaluator panic")
}

fn code(refusal: &CloseRefusal) -> String {
    refusal.code().to_owned()
}

/// Runs `sql` on the second connection under the race bound, then restores its lock timeout.
async fn bounded_write(client: &Client, sql: &str) -> std::result::Result<u64, String> {
    let sqlstate = |error: tokio_postgres::Error| {
        error
            .code()
            .map_or_else(|| error.to_string(), |state| state.code().to_owned())
    };
    client.batch_execute(LOCK_TIMEOUT).await.map_err(sqlstate)?;
    let written = client.execute(sql, &[]).await.map_err(sqlstate);
    client
        .batch_execute("RESET lock_timeout")
        .await
        .map_err(sqlstate)?;
    written
}

async fn title(client: &Client, task: &str) -> Result<String> {
    Ok(client
        .query_one(
            "SELECT title FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

fn stale(outcome: &std::result::Result<Closed, CloseRefusal>) -> bool {
    matches!(outcome, Err(CloseRefusal::Stale(task)) if task == CHILD)
}

#[test]
fn a_leaf_write_during_evaluation_commits_and_the_close_refuses_stale() -> Result<()> {
    with_close_database(async |client, pool| {
        let sql =
            format!("UPDATE tasks SET title = 'retitled mid-evaluation' WHERE id = '{CHILD}'");
        let evaluator = Gated::write(&client, &pool, 1, sql);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert_eq!(
            evaluator.seen(),
            Some(Seen::Write(Ok(1))),
            "the leaf row is writable while its evaluation is pending"
        );
        assert!(stale(&outcome), "{outcome:?}");
        assert_eq!(closed(&client, CHILD).await?, (false, None, None));
        assert_eq!(title(&client, CHILD).await?, "retitled mid-evaluation");
        assert_eq!(evaluator.calls(), [CHILD], "a stale leaf walks no ancestor");
        Ok(())
    })
}

#[test]
fn an_independent_close_during_evaluation_refuses_stale_without_a_second_close() -> Result<()> {
    with_close_database(async |client, pool| {
        let sql = format!(
            "UPDATE tasks SET closed_at = now(), closed_reason = 'closed elsewhere'
             WHERE id = '{CHILD}' AND closed_at IS NULL"
        );
        let evaluator = Gated::write(&client, &pool, 1, sql);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert_eq!(
            evaluator.seen(),
            Some(Seen::Write(Ok(1))),
            "another connection can close the leaf while its evaluation is pending"
        );
        assert!(stale(&outcome), "{outcome:?}");
        assert_eq!(
            closed(&client, CHILD).await?,
            (true, Some("closed elsewhere".into()), None),
            "the other close stands and this one writes nothing over it"
        );
        assert_eq!(closed(&client, ROOT).await?, (false, None, None));
        Ok(())
    })
}

#[test]
fn an_unlocked_input_added_during_evaluation_refuses_stale() -> Result<()> {
    with_close_database(async |client, pool| {
        // A claim row is a captured input (`claimants`) that today's locks never cover: its
        // foreign key takes KEY SHARE on the task row, which FOR NO KEY UPDATE admits. Only the
        // final recapture's full input equality can see it.
        let sql = format!(
            "INSERT INTO session_tasks (session_id, task_id, action)
             VALUES ('{OPERATOR}', '{CHILD}', 'claimed')"
        );
        let evaluator = Gated::write(&client, &pool, 1, sql);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert!(stale(&outcome), "{outcome:?}");
        assert_eq!(evaluator.seen(), Some(Seen::Write(Ok(1))));
        assert_eq!(closed(&client, CHILD).await?, (false, None, None));
        Ok(())
    })
}

#[test]
fn a_rule_change_during_evaluation_commits_and_the_close_refuses_stale() -> Result<()> {
    with_close_database(async |client, pool| {
        seed_rules(&client).await?;
        let sql = "UPDATE rule_definitions SET priority = 11
                   WHERE id = '50000000-0000-0000-0000-000000000001'"
            .to_owned();
        let evaluator = Gated::write(&client, &pool, 1, sql);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert_eq!(
            evaluator.seen(),
            Some(Seen::Write(Ok(1))),
            "rule definitions are writable while an evaluation is pending"
        );
        assert!(stale(&outcome), "{outcome:?}");
        assert_eq!(closed(&client, CHILD).await?, (false, None, None));
        Ok(())
    })
}

#[test]
fn an_ancestor_write_during_its_evaluation_stops_the_walk_and_the_leaf_commits() -> Result<()> {
    with_close_database(async |client, pool| {
        let sql = format!("UPDATE tasks SET title = 'retitled ancestor' WHERE id = '{ROOT}'");
        let evaluator = Gated::write(&client, &pool, 2, sql);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert_eq!(
            evaluator.seen(),
            Some(Seen::Write(Ok(1))),
            "the ancestor row is writable while its evaluation is pending"
        );
        assert!(
            matches!(&outcome, Ok(Closed { task_id, closed_ancestors })
                if task_id == CHILD && closed_ancestors.is_empty()),
            "a changed ancestor stops the walk as a stale ancestor does: {outcome:?}"
        );
        assert_eq!(evaluator.calls(), [CHILD, ROOT]);
        assert!(closed(&client, CHILD).await?.0, "the leaf commits");
        assert_eq!(closed(&client, ROOT).await?, (false, None, None));
        assert_eq!(title(&client, ROOT).await?, "retitled ancestor");
        Ok(())
    })
}

#[test]
fn an_evaluation_holds_no_transaction_and_no_pool_slot() -> Result<()> {
    with_close_database(async |client, pool| {
        let evaluator = Gated::new(&client, &pool, 1, During::Probe);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert_eq!(
            evaluator.seen(),
            Some(Seen::Probe {
                checked_out: 0,
                open_transactions: 0,
            }),
            "the await holds no pooled connection and no server transaction"
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        Ok(())
    })
}

#[test]
fn a_competing_close_of_the_same_task_refuses_stale_without_evaluating() -> Result<()> {
    with_close_database(async |client, pool| {
        let evaluator = Gated::new(&client, &pool, 1, During::CompetingClose);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert_eq!(
            evaluator.seen(),
            Some(Seen::Competing {
                answered: Some(Err("close_state_changed".into())),
                evaluations: 0,
            }),
            "the close-only mutex refuses a second close of the task at once"
        );
        assert!(
            matches!(&outcome, Ok(Closed { task_id, closed_ancestors })
                if task_id == CHILD && closed_ancestors == &[ROOT.to_owned()]),
            "{outcome:?}"
        );
        assert_eq!(
            closed(&client, CHILD).await?,
            (true, Some("done".into()), Some(CALLER.into()))
        );
        Ok(())
    })
}

#[test]
fn a_cancelled_close_releases_the_task_for_the_next_close() -> Result<()> {
    with_close_database(async |client, pool| {
        let close = request(CHILD, Some(CALLER));
        let pending = Pending::default();
        // The close is dropped as soon as its evaluation begins, so it is cancelled inside it.
        tokio::select! {
            outcome = close_task(&pool, &close, &pending) => {
                panic!("the pending evaluation never answers: {outcome:?}")
            }
            () = pending.entered.notified() => {}
        }
        let outcome = close_task(&pool, &close, &Scripted::allowing()).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn a_panicking_evaluation_releases_the_task_for_the_next_close() -> Result<()> {
    with_close_database(async |client, pool| {
        let pool = Arc::new(pool);
        let panicking = Arc::clone(&pool);
        let joined = tokio::spawn(async move {
            close_task(&panicking, &request(CHILD, Some(CALLER)), &Panicking)
                .await
                .is_ok()
        })
        .await;
        assert!(joined.is_err_and(|error| error.is_panic()));
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &Scripted::allowing()).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn an_attestation_appended_during_evaluation_refuses_stale() -> Result<()> {
    with_close_database(async |client, pool| {
        // The production append's lock contract: the task row FOR UPDATE, then the insert, in
        // one transaction. The record is valid, so only the changed history can refuse.
        let record = serde_json::json!({
            "kind": "implementation",
            "result": "approved",
            "summary": "appended mid-evaluation",
            "id": "60000000-0000-0000-0000-000000000001",
            "task_id": CHILD,
            "sequence": 1,
            "session_id": CALLER,
            "agent_definition": "synthetic",
            "agent_definition_hash": "0",
            "agent_capabilities": [],
            "created_at": "2026-01-02T00:00:00Z",
        });
        let sql = format!(
            "WITH locked AS (SELECT id FROM tasks WHERE id = '{CHILD}' FOR UPDATE)
             INSERT INTO task_comments (id, task_id, author, author_type, body)
             SELECT '60000000-0000-0000-0000-000000000001', id, '{CALLER}', 'task_attestation',
                    '{record}'
               FROM locked"
        );
        let evaluator = Gated::write(&client, &pool, 1, sql);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert_eq!(
            evaluator.seen(),
            Some(Seen::Write(Ok(1))),
            "the append takes the task row while its evaluation is pending"
        );
        assert!(stale(&outcome), "{outcome:?}");
        assert_eq!(closed(&client, CHILD).await?, (false, None, None));
        Ok(())
    })
}

#[test]
fn a_descendant_added_during_evaluation_refuses_stale() -> Result<()> {
    with_close_database(async |client, pool| {
        let sql = format!("UPDATE tasks SET parent_task_id = '{CHILD}' WHERE id = '{BLOCKER}'");
        let evaluator = Gated::write(&client, &pool, 1, sql);
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert_eq!(evaluator.seen(), Some(Seen::Write(Ok(1))));
        assert!(stale(&outcome), "{outcome:?}");
        assert_eq!(closed(&client, CHILD).await?, (false, None, None));
        Ok(())
    })
}
