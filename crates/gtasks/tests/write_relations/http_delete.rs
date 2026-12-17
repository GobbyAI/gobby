//! `DELETE /api/tasks/{id}` (`tasks.py:395-419`) closes the parent the delete vacated through
//! the family's bound closure evaluator. A denied parent stays open and the delete still
//! answers and publishes. A failure after the delete committed keeps the delete, answers
//! Python's 500 and publishes nothing. With no bound evaluator the route refuses before any
//! mutation. Synthetic evaluator only.

use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use axum::http::{Method, StatusCode};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use serde_json::{Value, json};
use tokio_postgres::Client;

use super::support::{CHILD, PROJECT, ROOT};
use super::{RecordingPublisher, bound_router, task_request, with_relations};

/// An attestation row whose body is not a stored record.
const BROKEN_ATTESTATION: &str = "60000000-0000-0000-0000-000000000001";

/// Answers every evaluation with one fixed decision and records each evaluated task id with
/// its `closure_intent`, in call order.
pub(super) struct Synthetic {
    allow: bool,
    calls: Mutex<Vec<(String, String)>>,
}

impl Synthetic {
    pub(super) fn allowing() -> Self {
        Self {
            allow: true,
            calls: Mutex::default(),
        }
    }

    fn blocking() -> Self {
        Self {
            allow: false,
            calls: Mutex::default(),
        }
    }

    fn evaluated(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

impl ClosureEvaluator for Synthetic {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        let task = snapshot.task["id"].as_str().unwrap_or_default().to_owned();
        let intent = snapshot.facts["closure_intent"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        self.calls.lock().unwrap().push((task.clone(), intent));
        let decision = ClosureDecision {
            allowed: self.allow,
            blockers: if self.allow {
                Vec::new()
            } else {
                vec!["synthetic block".into()]
            },
            policy_revision: "policy".into(),
            snapshot_revision: format!("revision-{task}"),
        };
        Box::pin(async move { Ok(decision) })
    }
}

async fn closed(client: &Client, task: &str) -> Result<(bool, Option<String>, Option<String>)> {
    let row = client
        .query_one(
            "SELECT closed_at IS NOT NULL, closed_reason, closed_in_session_id::text
             FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

async fn exists(client: &Client, task: &str) -> Result<bool> {
    Ok(client
        .query_opt("SELECT 1 FROM tasks WHERE id = $1::text::uuid", &[&task])
        .await?
        .is_some())
}

/// The one `task_deleted` publication for `CHILD`, read after the delete committed.
fn published_child_delete(publisher: &RecordingPublisher) -> Result<()> {
    let observed = publisher.publications.lock().unwrap();
    ensure!(
        observed.len() == 1,
        "expected one task_deleted publication, got {}",
        observed.len()
    );
    let frame = &observed[0].event;
    ensure!(
        frame["event"] == "task_deleted"
            && frame["task_id"] == CHILD
            && frame["task"] == json!({"id": CHILD, "owner_session_ref": null}),
        "task_deleted frame: {frame}"
    );
    ensure!(
        !observed[0].committed,
        "task_deleted was published before the delete committed"
    );
    Ok(())
}

async fn delete_child(
    url: &str,
    pool: Pool,
    evaluator: Option<Arc<dyn ClosureEvaluator>>,
) -> Result<(StatusCode, Value, Arc<RecordingPublisher>)> {
    let publisher = Arc::new(RecordingPublisher::new(url.to_owned(), "tasks"));
    let mut router = bound_router(pool, Arc::clone(&publisher), evaluator).await?;
    let (status, body) = task_request(
        &mut router,
        Method::DELETE,
        &format!("/api/tasks/{CHILD}"),
        Value::Null,
    )
    .await?;
    Ok((status, body, publisher))
}

#[test]
fn delete_closes_the_vacated_parent_through_the_bound_evaluator() -> Result<()> {
    with_relations(async |client, pool, url| {
        let evaluator = Arc::new(Synthetic::allowing());
        let (status, body, publisher) =
            delete_child(&url, pool, Some(Arc::clone(&evaluator) as _)).await?;
        ensure!(
            status == StatusCode::OK && body == json!({"deleted": true, "id": CHILD}),
            "delete answered {status} {body}"
        );
        ensure!(!exists(&client, CHILD).await?, "the child is still stored");
        ensure!(
            closed(&client, ROOT).await? == (true, Some("done".into()), None),
            "the vacated parent did not close as done without session attribution"
        );
        ensure!(
            evaluator.evaluated() == [(ROOT.to_owned(), "ancestor".to_owned())],
            "evaluated {:?}",
            evaluator.evaluated()
        );
        published_child_delete(&publisher)
    })
}

/// The delete releases the deleted task from the `claimed_tasks` of the session that lists it,
/// in the delete's transaction, and keeps its other claims (RED 3900; Python leaves the entry,
/// a declared difference).
#[test]
fn delete_releases_the_deleted_tasks_claim() -> Result<()> {
    const MACHINE: &str = "61000000-0000-4000-8000-000000000001";
    const HOLDER: &str = "61000000-0000-4000-8000-000000000002";
    with_relations(async |client, pool, url| {
        client
            .batch_execute(&format!(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'relations@example.invalid', 'relations', 'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT '{MACHINE}'::uuid, 'current', owner.id FROM owner;
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                       seq_num)
                 VALUES ('{HOLDER}'::uuid, '{HOLDER}', '{MACHINE}'::uuid, 'codex',
                         '{PROJECT}'::uuid, 'active', 1);
                 UPDATE tasks SET claimed_by_session_id = '{HOLDER}'::uuid
                 WHERE id = '{CHILD}'::uuid;"
            ))
            .await?;
        let variables = json!({
            "claimed_tasks": {CHILD: "#2", ROOT: "#1"},
            "active_task_id": CHILD,
            "task_claimed": true,
            "task_has_commits": true,
        });
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, $2::text::jsonb)",
                &[&HOLDER, &variables.to_string()],
            )
            .await?;
        let evaluator = Arc::new(Synthetic::allowing());
        let (status, body, _publisher) =
            delete_child(&url, pool, Some(Arc::clone(&evaluator) as _)).await?;
        ensure!(
            status == StatusCode::OK && body == json!({"deleted": true, "id": CHILD}),
            "delete answered {status} {body}"
        );
        let stored: Value = serde_json::from_str(
            &client
                .query_one(
                    "SELECT variables::text FROM session_variables
                     WHERE session_id = $1::text::uuid",
                    &[&HOLDER],
                )
                .await?
                .get::<_, String>(0),
        )?;
        let claims = json!({
            "claimed_tasks": stored["claimed_tasks"],
            "active_task_id": stored["active_task_id"],
            "task_claimed": stored["task_claimed"],
            "task_has_commits": stored["task_has_commits"],
        });
        ensure!(
            claims
                == json!({
                    "claimed_tasks": {ROOT: "#1"},
                    "active_task_id": null,
                    "task_claimed": true,
                    "task_has_commits": true,
                }),
            "holder's claims after the delete: {claims}"
        );
        Ok(())
    })
}

#[test]
fn denied_parent_stays_open_and_the_delete_still_publishes() -> Result<()> {
    with_relations(async |client, pool, url| {
        let evaluator = Arc::new(Synthetic::blocking());
        let (status, body, publisher) =
            delete_child(&url, pool, Some(Arc::clone(&evaluator) as _)).await?;
        ensure!(
            status == StatusCode::OK && body == json!({"deleted": true, "id": CHILD}),
            "delete answered {status} {body}"
        );
        ensure!(!exists(&client, CHILD).await?, "the child is still stored");
        ensure!(
            closed(&client, ROOT).await? == (false, None, None),
            "a denied parent closed"
        );
        ensure!(
            evaluator.evaluated() == [(ROOT.to_owned(), "ancestor".to_owned())],
            "evaluated {:?}",
            evaluator.evaluated()
        );
        published_child_delete(&publisher)
    })
}

#[test]
fn failure_after_commit_keeps_the_delete_and_publishes_nothing() -> Result<()> {
    with_relations(async |client, pool, url| {
        client
            .execute(
                "INSERT INTO task_comments (id, task_id, author, author_type, body)
                 VALUES ($1::text::uuid, $2::text::uuid, 'tester', 'task_attestation', 'not a record')",
                &[&BROKEN_ATTESTATION, &ROOT],
            )
            .await?;
        let evaluator = Arc::new(Synthetic::allowing());
        let (status, body, publisher) =
            delete_child(&url, pool, Some(Arc::clone(&evaluator) as _)).await?;
        ensure!(
            status == StatusCode::INTERNAL_SERVER_ERROR
                && body == json!({"detail": "Internal server error"}),
            "delete answered {status} {body}"
        );
        ensure!(
            !exists(&client, CHILD).await?,
            "the committed delete was undone"
        );
        ensure!(
            closed(&client, ROOT).await? == (false, None, None),
            "the parent closed without a captured snapshot"
        );
        ensure!(
            evaluator.evaluated().is_empty(),
            "evaluated {:?}",
            evaluator.evaluated()
        );
        let published = publisher.publications.lock().unwrap().len();
        ensure!(
            published == 0,
            "published {published} frames after a failed walk"
        );
        Ok(())
    })
}

#[test]
fn unbound_evaluator_refuses_before_any_mutation() -> Result<()> {
    with_relations(async |client, pool, url| {
        let (status, body, publisher) = delete_child(&url, pool, None).await?;
        ensure!(
            status == StatusCode::SERVICE_UNAVAILABLE,
            "delete answered {status} {body}"
        );
        ensure!(exists(&client, CHILD).await?, "the child was deleted");
        ensure!(
            closed(&client, ROOT).await? == (false, None, None),
            "the parent changed"
        );
        let published = publisher.publications.lock().unwrap().len();
        ensure!(
            published == 0,
            "published {published} frames without a delete"
        );
        Ok(())
    })
}
