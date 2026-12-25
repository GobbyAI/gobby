//! The native close service around one scripted evaluation boundary (tasks-family 3.7.1,
//! 3.7.8 and 3.7.12; D41; D63). Python's contract: `_evaluate_close`
//! (`src/gobby/mcp_proxy/tools/tasks/_lifecycle_close.py:46-277`), `prepare_closure`
//! (`src/gobby/tasks/closure_snapshot.py:138-269`), `_close_task_in_txn` and
//! `close_eligible_parent_chain` (`src/gobby/storage/tasks/_close.py:32-208`).
//!
//! The scripted [`ClosureEvaluator`] records exactly what the service forwards and returns a
//! scripted decision, failure or timeout. An evaluated policy's blockers are a decision; a
//! failed or timed-out evaluation is the owner boundary's refusal and never a decision.
//! Synthetic definitions only.

mod support;

#[path = "close_decision/await_window.rs"]
mod await_window;

#[path = "close_decision/envelope.rs"]
mod envelope;

#[path = "close_decision/fence.rs"]
mod fence;

#[path = "close_decision/vacated_parent.rs"]
mod vacated_parent;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::close::{CloseRefusal, CloseRequest, Closed, close_task};
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio_postgres::Client;

#[cfg(unix)]
use support::FOREIGN;
use support::{CHILD, FOREIGN_PROJECT, PROJECT, ROOT, with_database_url};

const WRITE_APP: &str = "gobby-gdaemon-task-close-test";
const WRITE_TOKEN: &str = "task-close-test";
const MACHINE: &str = "30000000-0000-0000-0000-000000000001";
/// A seat whose enabled installed definition is `CLOSER_DEFINITION`.
const CALLER: &str = "40000000-0000-0000-0000-000000000001";
/// An unspawned, unseated terminal: the operator.
const OPERATOR: &str = "40000000-0000-0000-0000-000000000002";
/// A spawned session with no definition.
const UNSEATED_AGENT: &str = "40000000-0000-0000-0000-000000000003";
/// A seat whose definition exists but is disabled.
const DISABLED_SEAT: &str = "40000000-0000-0000-0000-000000000004";
/// A seat whose definition respects task protections.
const GUARDED: &str = "40000000-0000-0000-0000-000000000005";
const CLOSER_DEFINITION: &str = "synthetic-closer";
/// Stored as written; already in Python's `sort_keys` compact form, so its bytes are the
/// digest input of `session_agent_definition` (`agent_resolver.py:41-43`).
/// `AgentDefinitionBody` requires `workflows.rule_selectors` (`agent_models.py:79,228`), and the
/// default `spawn` surface requires a nonblank `prompts.agent`.
const CLOSER_BODY: &str = r#"{"capabilities":["synthetic-capability"],"prompts":{"agent":"Synthetic."},"respect_task_protections":false,"workflows":{"rule_selectors":{}}}"#;
const LINKED_SHA: &str = "c0ffee0000000000000000000000000000000001";
/// Evaluator failure text that must never reach a refusal.
const WORKER_MARKER: &str = "worker-diagnostic-marker-7f3a";
/// An attestation row whose body is not a stored record.
const BROKEN_ATTESTATION: &str = "60000000-0000-0000-0000-000000000001";

type Outcome = Result<ClosureDecision, ClosureEvaluationError>;

fn with_close_database(test: impl AsyncFnOnce(Client, Pool) -> Result<()>) -> Result<()> {
    with_close_url(async move |client, pool, _url| test(client, pool).await)
}

/// [`with_close_database`], also passing the database URL for further connections.
fn with_close_url(test: impl AsyncFnOnce(Client, Pool, String) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&WRITE_TOKEN],
            )
            .await?;
        seed_definitions(&client).await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: WRITE_APP.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(WRITE_TOKEN, 1));
        test(client, pool, url).await
    })
}

/// Sessions, their seats and the synthetic definitions; no rule rows.
async fn seed_definitions(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'task-close@example.invalid', 'task close', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}', id FROM owner;
             INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, seq_num, agent_depth)
             VALUES ('{CALLER}', 'caller', '{MACHINE}', 'claude', '{PROJECT}', 1, 1),
                    ('{OPERATOR}', 'operator', '{MACHINE}', 'claude', '{PROJECT}', 2, 0),
                    ('{UNSEATED_AGENT}', 'unseated', '{MACHINE}', 'claude', '{PROJECT}', 3, 1),
                    ('{DISABLED_SEAT}', 'disabled', '{MACHINE}', 'claude', '{PROJECT}', 4, 0),
                    ('{GUARDED}', 'guarded', '{MACHINE}', 'claude', '{PROJECT}', 5, 1);
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{CALLER}', '{{\"_agent_type\": \"{CLOSER_DEFINITION}\"}}'),
                    ('{DISABLED_SEAT}', '{{\"_agent_type\": \"synthetic-disabled\"}}'),
                    ('{GUARDED}', '{{\"_agent_type\": \"synthetic-guarded\"}}');
             INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES (gen_random_uuid(), '{CLOSER_DEFINITION}', TRUE, '{CLOSER_BODY}', 'installed'),
                    (gen_random_uuid(), 'synthetic-disabled', FALSE,
                     '{{\"prompts\": {{\"agent\": \"Synthetic.\"}},
                       \"workflows\": {{\"rule_selectors\": {{}}}}}}', 'installed'),
                    (gen_random_uuid(), 'synthetic-guarded', TRUE,
                     '{{\"respect_task_protections\": true, \"prompts\": {{\"agent\": \"Synthetic.\"}},
                       \"workflows\": {{\"rule_selectors\": {{}}}}}}', 'installed'),
                    (gen_random_uuid(), 'default', TRUE,
                     '{{\"capabilities\": [\"synthetic-default-capability\"],
                       \"prompts\": {{\"agent\": \"Synthetic.\"}},
                       \"workflows\": {{\"rule_selectors\": {{}}}}}}', 'installed');"
        ))
        .await?;
    Ok(())
}

/// One rule row per ordering concern of `list_effective` (`rules.py:400-413`): priority, then
/// name, then id; a project row displaces a same-name global row; a foreign project's row and
/// a deleted row are absent; a disabled row stays.
async fn seed_rules(client: &Client) -> Result<()> {
    let body = r#"{"event":"task_close","effect":{"type":"block","reason":"synthetic"}}"#;
    let rows = [
        ("1", "NULL", "synthetic-rule-b", "TRUE", 10, "NULL"),
        ("2", "NULL", "synthetic-rule-a", "TRUE", 10, "NULL"),
        ("3", "NULL", "synthetic-rule-c", "TRUE", 5, "NULL"),
        ("4", "NULL", "synthetic-rule-d", "TRUE", 1, "NULL"),
        ("5", PROJECT, "synthetic-rule-d", "TRUE", 20, "NULL"),
        ("6", FOREIGN_PROJECT, "synthetic-rule-e", "TRUE", 1, "NULL"),
        ("7", "NULL", "synthetic-rule-f", "TRUE", 1, "now()"),
        ("8", "NULL", "synthetic-rule-g", "FALSE", 7, "NULL"),
    ];
    for (id, project, name, enabled, priority, deleted_at) in rows {
        let project = if project == "NULL" {
            project.to_owned()
        } else {
            format!("'{project}'")
        };
        client
            .batch_execute(&format!(
                "INSERT INTO rule_definitions
                    (id, project_id, name, enabled, priority, definition_json, deleted_at)
                 VALUES ('50000000-0000-0000-0000-00000000000{id}', {project}, '{name}',
                    {enabled}, {priority}, '{body}', {deleted_at})"
            ))
            .await?;
    }
    Ok(())
}

/// What one evaluation received.
struct Call {
    snapshot: ClosureSnapshot,
    agent: Value,
    rules: Vec<Value>,
}

/// The only test seam: records its inputs and answers from the script.
struct Scripted {
    script: Box<dyn Fn(&ClosureSnapshot) -> Outcome + Send + Sync>,
    calls: Mutex<Vec<Call>>,
}

impl Scripted {
    fn new(script: impl Fn(&ClosureSnapshot) -> Outcome + Send + Sync + 'static) -> Self {
        Self {
            script: Box::new(script),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn allowing() -> Self {
        Self::new(|snapshot| Ok(allow(snapshot)))
    }

    fn blocking() -> Self {
        Self::new(|snapshot| Ok(block(snapshot, &["inspect only"])))
    }

    /// Evaluated task ids with their `closure_intent`, in call order.
    fn evaluated(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| {
                let intent = call.snapshot.facts["closure_intent"].as_str();
                (
                    task_id(&call.snapshot).to_owned(),
                    intent.unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }
}

impl ClosureEvaluator for Scripted {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        agent: &'a Value,
        rules: &'a [Value],
    ) -> BoxFut<'a, Outcome> {
        self.calls.lock().unwrap().push(Call {
            snapshot: snapshot.clone(),
            agent: agent.clone(),
            rules: rules.to_vec(),
        });
        let outcome = (self.script)(snapshot);
        Box::pin(async move { outcome })
    }
}

fn task_id(snapshot: &ClosureSnapshot) -> &str {
    snapshot.task["id"].as_str().unwrap_or_default()
}

fn decision(snapshot: &ClosureSnapshot, blockers: &[&str]) -> ClosureDecision {
    ClosureDecision {
        allowed: blockers.is_empty(),
        blockers: blockers.iter().map(|&reason| reason.to_owned()).collect(),
        policy_revision: "policy".into(),
        snapshot_revision: format!("revision-{}", task_id(snapshot)),
    }
}

fn allow(snapshot: &ClosureSnapshot) -> ClosureDecision {
    decision(snapshot, &[])
}

fn block(snapshot: &ClosureSnapshot, blockers: &[&str]) -> ClosureDecision {
    decision(snapshot, blockers)
}

fn request(task: &str, session: Option<&str>) -> CloseRequest {
    CloseRequest {
        task_id: task.to_owned(),
        session_id: session.map(str::to_owned),
        reason: "done".to_owned(),
        facts: Map::new(),
        prospective_commits: None,
        expected_closure_revision: None,
    }
}

async fn tasks_table(client: &Client) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t",
            &[],
        )
        .await?
        .get(0))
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

/// Refuses with `code` and writes nothing.
async fn assert_refused(
    client: &Client,
    pool: &Pool,
    close: &CloseRequest,
    evaluator: &Scripted,
    code: &str,
) -> Result<CloseRefusal> {
    let before = tasks_table(client).await?;
    let refusal = match close_task(pool, close, evaluator).await {
        Err(refusal) => refusal,
        Ok(closed) => panic!("close must refuse with {code}, closed {closed:?}"),
    };
    assert_eq!(refusal.code(), code, "{refusal:?}");
    assert_eq!(
        tasks_table(client).await?,
        before,
        "a refused close writes nothing"
    );
    Ok(refusal)
}

/// The one evaluation of a close the scripted block refused.
async fn inspected(pool: &Pool, close: &CloseRequest) -> Result<Call> {
    let evaluator = Scripted::blocking();
    let refusal = close_task(pool, close, &evaluator).await;
    assert!(
        matches!(refusal, Err(CloseRefusal::Blocked(_))),
        "{refusal:?}"
    );
    let mut calls = evaluator.calls.into_inner().unwrap();
    assert_eq!(calls.len(), 1, "a blocked leaf walks no ancestor");
    Ok(calls.remove(0))
}

#[test]
fn allowed_leaf_close_walks_its_ancestor_through_the_boundary() -> Result<()> {
    with_close_database(async |client, pool| {
        let evaluator = Scripted::allowing();
        let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
        assert!(
            matches!(&outcome, Ok(Closed { task_id, closed_ancestors })
                if task_id == CHILD && closed_ancestors == &[ROOT.to_owned()]),
            "{outcome:?}"
        );
        assert_eq!(
            evaluator.evaluated(),
            [
                (CHILD.to_owned(), "explicit".to_owned()),
                (ROOT.to_owned(), "ancestor".to_owned()),
            ]
        );
        for task in [CHILD, ROOT] {
            assert_eq!(
                closed(&client, task).await?,
                (true, Some("done".into()), Some(CALLER.into()))
            );
        }
        Ok(())
    })
}

#[test]
fn blocked_decision_refuses_with_python_text_and_writes_nothing() -> Result<()> {
    with_close_database(async |client, pool| {
        let evaluator = Scripted::new(|snapshot| Ok(block(snapshot, &["first", "second"])));
        let refusal = assert_refused(
            &client,
            &pool,
            &request(CHILD, Some(CALLER)),
            &evaluator,
            "closure_policy",
        )
        .await?;
        assert!(
            matches!(&refusal, CloseRefusal::Blocked(decision)
                if decision.blockers == ["first", "second"] && !decision.allowed),
            "{refusal:?}"
        );
        assert_eq!(refusal.to_string(), "Task closure blocked: first; second");
        assert_eq!(
            evaluator.evaluated().len(),
            1,
            "a blocked leaf walks no ancestor"
        );
        Ok(())
    })
}

#[test]
fn changed_snapshot_revision_refuses_as_stale() -> Result<()> {
    with_close_database(async |client, pool| {
        let mut close = request(CHILD, Some(CALLER));
        close.expected_closure_revision = Some("revision-from-an-earlier-preview".into());
        let evaluator = Scripted::allowing();
        let refusal =
            assert_refused(&client, &pool, &close, &evaluator, "close_state_changed").await?;
        assert!(!matches!(refusal, CloseRefusal::Blocked(_)), "{refusal:?}");
        Ok(())
    })
}

#[test]
fn matching_snapshot_revision_closes() -> Result<()> {
    with_close_database(async |client, pool| {
        let mut close = request(CHILD, Some(CALLER));
        close.expected_closure_revision = Some(format!("revision-{CHILD}"));
        let outcome = close_task(&pool, &close, &Scripted::allowing()).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(closed(&client, CHILD).await?.0);
        Ok(())
    })
}

#[test]
fn allowed_close_records_the_commit_set_used_for_the_decision() -> Result<()> {
    with_close_database(async |client, pool| {
        let evaluator = Scripted::allowing();
        let mut close = request(CHILD, Some(CALLER));
        close.prospective_commits = Some(vec![LINKED_SHA.to_owned()]);
        close
            .facts
            .insert("candidate_commit_sha".to_owned(), json!(LINKED_SHA));
        close_task(&pool, &close, &evaluator).await?;
        assert_eq!(
            evaluator.calls.lock().unwrap()[0].snapshot.task["commits"],
            json!([LINKED_SHA]),
            "the evaluator must see the commits the close will record"
        );
        let row = client
            .query_one(
                "SELECT commits, closed_commit_sha FROM tasks WHERE id = $1::text::uuid",
                &[&CHILD],
            )
            .await?;
        assert_eq!(
            row.try_get::<_, Option<Value>>(0)?,
            Some(json!([LINKED_SHA]))
        );
        assert_eq!(
            row.try_get::<_, Option<String>>(1)?.as_deref(),
            Some(LINKED_SHA)
        );
        Ok(())
    })
}

#[test]
fn failed_or_timed_out_evaluation_refuses_as_snapshot_unavailable() -> Result<()> {
    let failures: [fn() -> ClosureEvaluationError; 2] = [
        || ClosureEvaluationError::Failed(format!("worker op failed: {WORKER_MARKER}")),
        || ClosureEvaluationError::TimedOut,
    ];
    for failure in failures {
        with_close_database(async |client, pool| {
            let evaluator = Scripted::new(move |_| Err(failure()));
            let refusal = assert_refused(
                &client,
                &pool,
                &request(CHILD, Some(CALLER)),
                &evaluator,
                "closure_snapshot_unavailable",
            )
            .await?;
            assert!(
                !matches!(refusal, CloseRefusal::Blocked(_)),
                "an evaluation failure is no policy decision: {refusal:?}"
            );
            let shown = format!("{refusal} {refusal:?}");
            assert!(
                !shown.contains(WORKER_MARKER),
                "the refusal carries no evaluator text: {shown}"
            );
            assert_eq!(evaluator.evaluated().len(), 1);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn ancestor_without_an_allowed_decision_stays_open_while_the_leaf_closes() -> Result<()> {
    let ancestor_outcomes: [fn(&ClosureSnapshot) -> Outcome; 3] = [
        |snapshot| Ok(block(snapshot, &["ancestor evidence missing"])),
        |_| Err(ClosureEvaluationError::Failed("worker op failed".into())),
        |_| Err(ClosureEvaluationError::TimedOut),
    ];
    for ancestor in ancestor_outcomes {
        with_close_database(async |client, pool| {
            let evaluator = Scripted::new(move |snapshot| {
                if task_id(snapshot) == ROOT {
                    ancestor(snapshot)
                } else {
                    Ok(allow(snapshot))
                }
            });
            let outcome = close_task(&pool, &request(CHILD, Some(CALLER)), &evaluator).await;
            assert!(
                matches!(&outcome, Ok(Closed { task_id, closed_ancestors })
                    if task_id == CHILD && closed_ancestors.is_empty()),
                "{outcome:?}"
            );
            assert_eq!(
                evaluator.evaluated(),
                [
                    (CHILD.to_owned(), "explicit".to_owned()),
                    (ROOT.to_owned(), "ancestor".to_owned()),
                ]
            );
            assert!(closed(&client, CHILD).await?.0, "the leaf commits");
            assert_eq!(
                closed(&client, ROOT).await?,
                (false, None, None),
                "the ancestor stays open"
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn ancestor_capture_failure_rolls_back_the_leaf_close() -> Result<()> {
    with_close_database(async |client, pool| {
        client
            .execute(
                "INSERT INTO task_comments (id, task_id, author, author_type, body)
                 VALUES ($1::text::uuid, $2::text::uuid, 'tester', 'task_attestation', 'not a record')",
                &[&BROKEN_ATTESTATION, &ROOT],
            )
            .await?;
        let evaluator = Scripted::allowing();
        let refusal = assert_refused(
            &client,
            &pool,
            &request(CHILD, Some(CALLER)),
            &evaluator,
            "closure_snapshot_unavailable",
        )
        .await?;
        assert!(
            matches!(refusal, CloseRefusal::SnapshotUnavailable(_)),
            "{refusal:?}"
        );
        assert_eq!(
            evaluator.evaluated(),
            [(CHILD.to_owned(), "explicit".to_owned())],
            "the ancestor's capture fails before its evaluation"
        );
        assert_eq!(closed(&client, CHILD).await?, (false, None, None));
        Ok(())
    })
}

#[test]
fn evaluator_receives_the_captured_definition_and_ordered_effective_rules() -> Result<()> {
    with_close_database(async |client, pool| {
        seed_rules(&client).await?;
        let call = inspected(&pool, &request(CHILD, Some(CALLER))).await?;
        assert_eq!(call.agent["name"], CLOSER_DEFINITION);
        assert_eq!(call.agent["capabilities"], json!(["synthetic-capability"]));
        let order: Vec<(&str, &str)> = call
            .rules
            .iter()
            .map(|rule| {
                (
                    rule["name"].as_str().unwrap_or_default(),
                    rule["id"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            order,
            [
                ("synthetic-rule-c", "50000000-0000-0000-0000-000000000003"),
                ("synthetic-rule-g", "50000000-0000-0000-0000-000000000008"),
                ("synthetic-rule-a", "50000000-0000-0000-0000-000000000002"),
                ("synthetic-rule-b", "50000000-0000-0000-0000-000000000001"),
                ("synthetic-rule-d", "50000000-0000-0000-0000-000000000005"),
            ]
        );
        assert_eq!(call.rules[4]["project_id"], PROJECT);
        assert_eq!(call.rules[1]["enabled"], false);
        assert_eq!(
            Value::Object(call.snapshot.caller.clone()),
            json!({
                "session_id": CALLER,
                "definition": CLOSER_DEFINITION,
                "definition_hash": hex(&Sha256::digest(CLOSER_BODY.as_bytes())),
                "capabilities": ["synthetic-capability"],
                "project_id": PROJECT,
                "machine_id": MACHINE,
            })
        );
        assert_eq!(call.snapshot.event, "task_close");
        assert_eq!(call.snapshot.reason, "done");
        assert_eq!(call.snapshot.facts["project_policy"], json!({}));
        assert_eq!(call.snapshot.facts["project_policy_available"], true);
        Ok(())
    })
}

#[test]
fn caller_facts_pass_through_and_captured_facts_win() -> Result<()> {
    with_close_database(async |_client, pool| {
        let mut close = request(CHILD, Some(CALLER));
        close.facts = json!({
            "repository_available": true,
            "commit_shas": [LINKED_SHA],
            "children": "forged",
            "claimants": "forged",
            "project_policy_available": "forged",
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        let facts = inspected(&pool, &close).await?.snapshot.facts;
        assert_eq!(facts["closure_intent"], "explicit");
        assert_eq!(facts["repository_available"], true);
        assert_eq!(facts["commit_shas"], json!([LINKED_SHA]));
        assert_eq!(facts["children"], json!([]));
        assert_eq!(facts["children_closed"], true);
        assert_eq!(facts["claimants"], json!([]));
        assert_eq!(facts["project_policy_available"], true);
        Ok(())
    })
}

#[test]
fn sessionless_and_operator_closes_use_the_default_definition() -> Result<()> {
    for (session, project, machine) in [
        (None, Value::Null, Value::Null),
        (Some(OPERATOR), json!(PROJECT), json!(MACHINE)),
    ] {
        with_close_database(async |_client, pool| {
            let call = inspected(&pool, &request(CHILD, session)).await?;
            let caller = &call.snapshot.caller;
            assert_eq!(caller["definition"], "default");
            assert_eq!(
                caller["capabilities"],
                json!(["synthetic-default-capability"])
            );
            assert_eq!(caller["session_id"], json!(session));
            assert_eq!(caller["project_id"], project);
            assert_eq!(caller["machine_id"], machine);
            assert_eq!(call.agent["name"], "default");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn non_operator_session_without_an_enabled_definition_refuses() -> Result<()> {
    for session in [UNSEATED_AGENT, DISABLED_SEAT] {
        with_close_database(async |client, pool| {
            let evaluator = Scripted::allowing();
            assert_refused(
                &client,
                &pool,
                &request(CHILD, Some(session)),
                &evaluator,
                "closure_snapshot_unavailable",
            )
            .await?;
            assert!(
                evaluator.evaluated().is_empty(),
                "{session} never reaches the evaluator"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// A registered primary checkout with its project metadata.
struct Checkout(PathBuf);

impl Checkout {
    /// Metadata that cannot be read as a policy.
    async fn malformed(client: &Client) -> Result<Self> {
        let metadata = r#"{"task_protection_policy":{"foreign_claims":"false"}}"#;
        Self::create(client, PROJECT, metadata).await
    }

    async fn create(client: &Client, project: &str, metadata: &str) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-task-close-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let checkout = Self(root);
        fs::create_dir(checkout.0.join(".gobby"))?;
        fs::write(checkout.0.join(".gobby/project.json"), metadata)?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &project, &checkout.0.to_str().unwrap()],
            )
            .await?;
        Ok(checkout)
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn unreadable_protection_policy_refuses_before_evaluation_without_candidate() -> Result<()> {
    with_close_database(async |client, pool| {
        let _checkout = Checkout::malformed(&client).await?;
        client
            .execute(
                "UPDATE tasks SET commits = $1 WHERE id = $2::text::uuid",
                &[&json!([LINKED_SHA]), &CHILD],
            )
            .await?;
        let evaluator = Scripted::allowing();
        let refusal = assert_refused(
            &client,
            &pool,
            &request(CHILD, Some(GUARDED)),
            &evaluator,
            "task_protection_policy_unavailable",
        )
        .await?;
        assert!(evaluator.evaluated().is_empty());
        let shown = format!("{refusal} {refusal:?}");
        assert!(
            !shown.contains(LINKED_SHA),
            "D63: no candidate is disclosed: {shown}"
        );
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn pending_recovery_in_an_ancestors_project_refuses_a_close_without_candidate() -> Result<()> {
    with_close_database(async |client, pool| {
        let _own = Checkout::create(&client, PROJECT, "{}").await?;
        let ancestor = Checkout::create(&client, FOREIGN_PROJECT, "{}").await?;
        let recovery = ancestor.0.join(".gobby/.project-update-recovery");
        fs::create_dir(&recovery)?;
        // Any other mode is refused as RecoveryInvalid before the entries are read.
        fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700))?;
        fs::write(recovery.join("pending.json"), "{}")?;
        client
            .execute(
                "UPDATE tasks SET commits = $1, parent_task_id = $2::text::uuid
                 WHERE id = $3::text::uuid",
                &[&json!([LINKED_SHA]), &FOREIGN, &CHILD],
            )
            .await?;
        let evaluator = Scripted::allowing();
        let close = request(CHILD, Some(GUARDED));
        let refusal = assert_refused(
            &client,
            &pool,
            &close,
            &evaluator,
            "task_protection_policy_unavailable",
        )
        .await?;
        assert!(evaluator.evaluated().is_empty());
        let shown = format!("{refusal} {refusal:?}");
        assert!(shown.contains("PendingRecovery"), "{shown}");
        assert!(
            !shown.contains(LINKED_SHA),
            "D63: no candidate is disclosed: {shown}"
        );
        // The recovery entry alone refused: without it the same close reaches the evaluator.
        fs::remove_dir_all(recovery)?;
        let _ = close_task(&pool, &close, &evaluator).await;
        assert!(!evaluator.evaluated().is_empty());
        Ok(())
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
