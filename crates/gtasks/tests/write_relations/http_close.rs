//! `POST /api/tasks/{id}/close` (`tasks_lifecycle_routes.py:189-228`) on the Tasks family
//! router, against the `tasks_http_close_*` recordings and the Python source where a row says so.
//!
//! The route closes through the plain close engine. Its policy facts hold no Git evidence, the
//! claim gate and task protections of the MCP close do not apply, and the session named in the
//! body selects the policy and the attribution as it does in Python. It proves no authority, so
//! the route stays dormant until the front door establishes operator authority without the body.
//!
//! Named difference: a close that links a commit writes one time to `closed_at` and
//! `updated_at`, where Python's separate link write leaves `updated_at` later.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use gobby_core::route_family::BoxFut;
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_test_support::hub_guard::database_url_for_tests;

use super::super::support::FOREIGN_PROJECT;
use super::super::{BASE, bound_router, homed_router, task_request};
use super::*;

const CLOSED: &str = "(SELECT id FROM tasks WHERE closed_at IS NOT NULL) AS closed";
const FOREIGN_SESSION: &str = "53000000-0000-4000-8000-000000000004";
const BLOCKER_TEXT: &str = "synthetic-close-needs-implementation";

/// What the scripted policy answers.
#[derive(Clone, Copy)]
enum Policy {
    Allow,
    Block,
    Fail,
    RequireIntegratedCandidate,
}

/// A policy that keeps every snapshot it was asked about.
struct Scripted {
    policy: Policy,
    seen: Mutex<Vec<Value>>,
}

impl Scripted {
    fn new(policy: Policy) -> Arc<Self> {
        Arc::new(Self {
            policy,
            seen: Mutex::new(Vec::new()),
        })
    }

    fn seen(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }
}

impl ClosureEvaluator for Scripted {
    fn evaluate<'a>(
        &'a self,
        snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        self.seen.lock().unwrap().push(json!({
            "task": snapshot.task,
            "caller": snapshot.caller,
            "reason": snapshot.reason,
            "facts": snapshot.facts,
        }));
        let allowed = match self.policy {
            Policy::Allow => true,
            Policy::RequireIntegratedCandidate => {
                let candidate = snapshot.facts.get("candidate_commit_sha");
                snapshot
                    .facts
                    .get("integration_ancestry")
                    .and_then(Value::as_bool)
                    == Some(true)
                    && candidate.and_then(Value::as_str).is_some()
                    && candidate == snapshot.facts.get("integration_target_tip")
            }
            Policy::Block | Policy::Fail => false,
        };
        let outcome = match self.policy {
            Policy::Fail => Err(ClosureEvaluationError::Failed("synthetic failure".into())),
            Policy::Allow | Policy::Block | Policy::RequireIntegratedCandidate => {
                Ok(ClosureDecision {
                    allowed,
                    blockers: if allowed {
                        Vec::new()
                    } else {
                        vec![BLOCKER_TEXT.into()]
                    },
                    policy_revision: "policy".into(),
                    snapshot_revision: "snapshot".into(),
                })
            }
        };
        Box::pin(async move { outcome })
    }
}

/// A row that needs the hub: an unset `DATABASE_URL` fails it instead of skipping it.
fn with_hub(test: impl AsyncFnOnce(Client, Pool, String) -> Result<()>) -> Result<()> {
    database_url_for_tests()?;
    with_relations(test)
}

async fn close(
    router: &mut Router,
    task: &str,
    body: Option<Value>,
) -> Result<(StatusCode, Value)> {
    lifecycle(router, api_key(), task, "close", body).await
}

fn body_of(case: &Value) -> Option<Value> {
    Some(case["request"]["body"].clone()).filter(|body| !body.is_null())
}

fn detail(text: &str) -> Expected {
    (400, json!({"detail": text}))
}

/// One refused body field, as FastAPI lists it.
fn field(kind: &str, name: &str, message: &str, input: Value, ctx: Option<Value>) -> Expected {
    let mut error = json!({"type": kind, "loc": ["body", name], "msg": message, "input": input});
    if let Some(ctx) = ctx {
        error["ctx"] = ctx;
    }
    (400, json!({"detail": [error]}))
}

async fn row(client: &Client, task: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT to_jsonb(t) FROM tasks t WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

/// The columns a close without a commit writes, in the answer and in the row.
async fn closed_as(
    client: &Client,
    task: &str,
    body: &Value,
    reason: &str,
    session: Option<&str>,
) -> Result<()> {
    let stored = row(client, task).await?;
    for (label, value) in [("answer", body), ("row", &stored)] {
        ensure!(
            value["closed_reason"] == reason
                && value["closed_in_session_id"] == json!(session)
                && value["claimed_by_session_id"].is_null()
                && value["closed_commit_sha"].is_null()
                && value["closed_at"].is_string()
                && value["closed_at"] == value["updated_at"],
            "{task} {label}: {value}"
        );
    }
    ensure!(body["state"]["name"] == "closed", "{task}: {body}");
    Ok(())
}

/// A daemon home with a machine id, and the project's registered checkout under it.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Home {
    /// The home alone; the project has no checkout on this machine.
    fn create() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-close-route-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let mut home = Self(root);
        home.0 = home.0.canonicalize()?;
        fs::write(home.0.join("machine_id"), MACHINE)?;
        Ok(home)
    }

    /// The recordings' base history, then one child commit. `seed_sessions` comes first: it
    /// creates the machine.
    async fn with_history(client: &Client) -> Result<(Self, String)> {
        let home = Self::create()?;
        home.register(client, "{}").await?;
        home.git(&["init", "-q", "-b", "trunk"], 0)?;
        // The recorder fixed Git's abbreviation at 12.
        home.git(&["config", "core.abbrev", "12"], 0)?;
        let base = home.commit("README.md", "Synthetic base.\n", "synthetic-base", 1)?;
        ensure!(base == BASE, "base history is {base}");
        let child = home.commit("child.txt", "Synthetic child.\n", "synthetic-child", 2)?;
        Ok((home, child))
    }

    fn checkout(&self) -> PathBuf {
        self.0.join("checkout")
    }

    async fn register(&self, client: &Client, metadata: &str) -> Result<()> {
        fs::create_dir_all(self.checkout().join(".gobby"))?;
        fs::write(self.checkout().join(".gobby/project.json"), metadata)?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &self.checkout().to_str().unwrap()],
            )
            .await?;
        Ok(())
    }

    fn commit(&self, path: &str, text: &str, message: &str, second: u32) -> Result<String> {
        fs::write(self.checkout().join(path), text)?;
        self.git(&["add", "--", path], second)?;
        self.git(&["commit", "-q", "-m", message], second)?;
        self.git(&["rev-parse", "HEAD"], second)
    }

    fn git(&self, args: &[&str], second: u32) -> Result<String> {
        let date = format!("2026-01-01T00:00:{second:02}Z");
        let output = Command::new("/usr/bin/git")
            .current_dir(self.checkout())
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .args([
                "-c",
                "user.name=Corpus",
                "-c",
                "user.email=corpus@example.test",
            ])
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }
}

#[test]
fn a_close_writes_the_reason_and_publishes_after_commit() -> Result<()> {
    with_hub(async |client, pool, url| {
        let cases = [
            (recording!("tasks_http_close_no_body"), BLOCKER, "done"),
            (
                recording!("tasks_http_close_reason"),
                BLOCKED_CHILD,
                "obsolete",
            ),
            (
                recording!("tasks_http_close_sessionless_default"),
                CHILD,
                "done",
            ),
        ];
        let publisher = probe(&url, CLOSED);
        let mut router = family_router(pool, publisher.clone()).await?;
        for (published, (case, task, reason)) in (1..).zip(&cases) {
            let actual = close(&mut router, task, body_of(case)).await?;
            answered(case, &actual, &publisher, published, "task_closed", task)?;
            closed_as(&client, task, &actual.1, reason, None).await?;
        }
        Ok(())
    })
}

/// The recorded claim-gate case: the caller is not the claimant, and the close still goes ahead.
#[test]
fn a_named_session_is_recorded_and_needs_no_claim() -> Result<()> {
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&PARENT, &BLOCKED_CHILD],
            )
            .await?;
        let publisher = probe(&url, CLOSED);
        let policy = Scripted::new(Policy::Allow);
        let mut router = bound_router(pool, publisher.clone(), Some(policy.clone())).await?;
        let cases = [
            (recording!("tasks_http_close_session_id"), BLOCKER),
            (
                recording!("tasks_http_close_skips_mcp_claim_gate"),
                BLOCKED_CHILD,
            ),
        ];
        for (published, (case, task)) in (1..).zip(&cases) {
            let actual = close(&mut router, task, body_of(case)).await?;
            answered(case, &actual, &publisher, published, "task_closed", task)?;
            closed_as(&client, task, &actual.1, "done", Some(HOLDER)).await?;
        }
        let seen = policy.seen();
        ensure!(
            !seen.is_empty()
                && seen
                    .iter()
                    .all(|seen| seen["caller"]["session_id"] == HOLDER),
            "policy saw {seen:?}"
        );
        Ok(())
    })
}

/// Python archives the plan of every ancestor epic the close also closed
/// (`storage/tasks/_close.py::_schedule_ancestor_epic_archive`). This route leaves the plan of
/// the task named in the request alone, as Python's does.
#[test]
fn closing_the_last_child_archives_the_plans_of_its_ancestor_epics() -> Result<()> {
    archives_ancestor_plans(async |router| close(router, CHILD, None).await)?;
    Ok(())
}

/// A delete or a reparent of the last open child closes the same chain
/// (`storage/tasks/_close.py::close_eligible_parent_chain`).
#[test]
fn deleting_the_last_child_archives_the_plans_of_its_ancestor_epics() -> Result<()> {
    archives_ancestor_plans(async |router| {
        let path = format!("/api/tasks/{CHILD}");
        task_request(router, Method::DELETE, &path, Value::Null).await
    })?;
    Ok(())
}

#[test]
fn reparenting_the_last_child_archives_the_plans_of_its_ancestor_epics() -> Result<()> {
    archives_ancestor_plans(async |router| {
        let path = format!("/api/tasks/{CHILD}");
        let body = json!({"parent_task_id": null});
        task_request(router, Method::PATCH, &path, body).await
    })?;
    Ok(())
}

/// Sends one request that takes the last open child from a chain of two epics, each with a plan.
fn archives_ancestor_plans(
    request: impl AsyncFnOnce(&mut Router) -> Result<(StatusCode, Value)>,
) -> Result<()> {
    with_hub(async move |client, pool, url| {
        seed_sessions(&client).await?;
        let home = Home::create()?;
        home.register(&client, "{}").await?;
        fs::create_dir_all(home.checkout().join(".gobby/plans"))?;
        for (task, parent, seq, plan) in [
            (CHILD, Some(ROOT), 2, "named"),
            (ROOT, Some(BLOCKER), 1, "parent"),
            (BLOCKER, None, 5, "grandparent"),
        ] {
            client
                .execute(
                    "UPDATE tasks SET task_type = 'epic', parent_task_id = $1::text::uuid
                     WHERE id = $2::text::uuid",
                    &[&parent, &task],
                )
                .await?;
            let path = format!(".gobby/plans/{plan}.md");
            fs::write(home.checkout().join(&path), plan)?;
            client
                .execute(
                    "INSERT INTO plans
                        (id, project_id, plan_id, plan_path, plan_kind, state, root_task_ref)
                     VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, 'implementation',
                             'active', $4)",
                    &[&PROJECT, &plan, &path, &format!("#{seq}")],
                )
                .await?;
        }
        let policy = Scripted::new(Policy::Allow);
        let publisher = probe(&url, CLOSED);
        let mut router = homed_router(pool, publisher, Some(policy), home.0.clone()).await?;
        let (status, body) = request(&mut router).await?;
        ensure!(status == StatusCode::OK, "answered {status} {body}");
        for task in [ROOT, BLOCKER] {
            let ancestor = row(&client, task).await?;
            ensure!(ancestor["closed_at"].is_string(), "ancestor: {ancestor}");
        }
        for (plan, state, path) in [
            ("named", "active", ".gobby/plans/named.md"),
            ("parent", "archived", ".gobby/plans/completed/parent.md"),
            (
                "grandparent",
                "archived",
                ".gobby/plans/completed/grandparent.md",
            ),
        ] {
            let stored = client
                .query_one(
                    "SELECT state, plan_path, archived_at IS NOT NULL FROM plans
                     WHERE project_id = $1::text::uuid AND plan_id = $2",
                    &[&PROJECT, &plan],
                )
                .await?;
            let stored: (String, String, bool) = (stored.get(0), stored.get(1), stored.get(2));
            ensure!(
                stored == (state.to_owned(), path.to_owned(), state == "archived"),
                "{plan} plan: {stored:?}"
            );
            ensure!(
                fs::read_to_string(home.checkout().join(path))? == plan,
                "{plan} plan file"
            );
        }
        Ok(())
    })
}

/// Only the closed task is published.
#[test]
fn closing_the_last_child_closes_its_ancestor() -> Result<()> {
    for (case, kind) in [
        (recording!("tasks_http_close_ancestor_auto_close"), "task"),
        (recording!("tasks_http_close_epic_ancestor"), "epic"),
    ] {
        with_hub(async |client, pool, url| {
            client
                .execute(
                    "UPDATE tasks SET task_type = $1 WHERE id = $2::text::uuid",
                    &[&kind, &ROOT],
                )
                .await?;
            let publisher = probe(&url, CLOSED);
            let mut router = family_router(pool, publisher.clone()).await?;
            let actual = close(&mut router, CHILD, body_of(&case)).await?;
            answered(&case, &actual, &publisher, 1, "task_closed", CHILD)?;
            closed_as(&client, CHILD, &actual.1, "done", None).await?;
            let parent = row(&client, ROOT).await?;
            ensure!(
                parent["closed_reason"] == "done" && parent["closed_at"].is_string(),
                "{kind} ancestor: {parent}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn a_commit_is_linked_with_the_close_and_hidden_from_the_policy_facts() -> Result<()> {
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        client
            .execute(
                "INSERT INTO rule_definitions
                   (id, project_id, name, enabled, priority, definition_json, source)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'synthetic-http-policy',
                         true, 10, $2, 'installed')",
                &[
                    &PROJECT,
                    &json!({"effects": [{
                        "type": "set_variable",
                        "variable": "project_policy",
                        "value": {"integration_branch": false}
                    }]}),
                ],
            )
            .await?;
        let (home, _) = Home::with_history(&client).await?;
        let publisher = probe(&url, CLOSED);
        let policy = Scripted::new(Policy::Allow);
        let mut router = homed_router(
            pool,
            publisher.clone(),
            Some(policy.clone()),
            home.0.clone(),
        )
        .await?;
        let case = recording!("tasks_http_close_commit_sha");
        let actual = close(&mut router, BLOCKER, body_of(&case)).await?;
        answered(&case, &actual, &publisher, 1, "task_closed", BLOCKER)?;
        let recorded = &case["response"]["body"];
        let stored = row(&client, BLOCKER).await?;
        for (label, value) in [("answer", &actual.1), ("row", &stored)] {
            ensure!(
                value["closed_commit_sha"] == recorded["closed_commit_sha"]
                    && value["commits"] == recorded["commits"]
                    && value["closed_reason"] == "done"
                    // The named difference: Python leaves `updated_at` later.
                    && value["closed_at"] == value["updated_at"],
                "{label}: {value}"
            );
        }
        let seen = policy.seen();
        ensure!(seen.len() == 1, "policy ran {} times", seen.len());
        ensure!(
            seen[0]["task"]["commits"] == recorded["commits"]
                && seen[0]["facts"]["closure_intent"] == "explicit"
                && seen[0]["facts"]["project_policy"]["integration_branch"] == false
                && [
                    "candidate_commit_sha",
                    "commit_shas",
                    "integration_ancestry"
                ]
                .iter()
                .all(|fact| seen[0]["facts"].get(fact).is_none()),
            "policy saw {}",
            seen[0]
        );
        Ok(())
    })
}

#[test]
fn a_prelinked_http_close_uses_the_configured_branch_with_attached_or_detached_head() -> Result<()>
{
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        let (home, candidate) = Home::with_history(&client).await?;
        client
            .execute(
                "INSERT INTO rule_definitions
                   (id, project_id, name, enabled, priority, definition_json, source)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'synthetic-integration-policy',
                         true, 10, $2, 'installed')",
                &[
                    &PROJECT,
                    &json!({"effects": [{
                        "type": "set_variable",
                        "variable": "project_policy",
                        "value": {"integration_branch": "trunk"}
                    }]}),
                ],
            )
            .await?;
        let links = json!([&candidate[..12]]);
        let mut router = homed_router(
            pool,
            probe(&url, CLOSED),
            Some(Scripted::new(Policy::RequireIntegratedCandidate)),
            home.0.clone(),
        )
        .await?;
        let mut outcomes = Vec::new();
        for (task, detached) in [(BLOCKER, false), (BLOCKED_CHILD, true)] {
            if detached {
                // HEAD cannot establish ancestry. The configured branch still contains the link.
                home.git(&["switch", "--detach", BASE], 0)?;
            }
            client
                .execute(
                    "UPDATE tasks SET commits = $1 WHERE id = $2::text::uuid",
                    &[&links, &task],
                )
                .await?;
            let (status, task_before) = task_request(
                &mut router,
                Method::GET,
                &format!("/api/tasks/{task}"),
                Value::Null,
            )
            .await?;
            ensure!(
                status == StatusCode::OK && task_before["commits"] == links,
                "prelinked task {task}: {status} {task_before}"
            );
            let body = json!({"commit_sha": candidate, "session_id": HOLDER});
            let (status, body) = close(&mut router, task, Some(body)).await?;
            outcomes.push((detached, status, body));
        }
        ensure!(
            outcomes
                .iter()
                .all(|(_, status, body)| *status == StatusCode::OK
                    && body["closed_commit_sha"] == candidate
                    && body["commits"] == links),
            "close results (detached, status, body): {outcomes:?}"
        );
        Ok(())
    })
}

/// `_transitions_facade.py:215`: a named commit stays where it is, unless the last link is
/// another commit and it descends from all the others. The SHA is stored as it was given.
#[test]
fn a_commit_already_linked_moves_to_the_tip_only_as_a_descendant() -> Result<()> {
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        let (home, child) = Home::with_history(&client).await?;
        let (base, tip) = (&BASE[..12], &child[..12]);
        let publisher = probe(&url, CLOSED);
        let mut router = homed_router(
            pool,
            publisher.clone(),
            Some(Scripted::new(Policy::Allow)),
            home.0.clone(),
        )
        .await?;
        let cases = [
            (BLOCKER, json!([tip, base]), child.as_str(), [base, tip]),
            (BLOCKED_CHILD, json!([base, tip]), base, [base, tip]),
        ];
        for (task, links, given, expected) in cases {
            client
                .execute(
                    "UPDATE tasks SET commits = $1 WHERE id = $2::text::uuid",
                    &[&links, &task],
                )
                .await?;
            // Surrounding whitespace is stripped by the request model.
            let body = json!({"commit_sha": format!(" {given} ")});
            let (status, body) = close(&mut router, task, Some(body)).await?;
            ensure!(
                status == StatusCode::OK
                    && body["commits"] == json!(expected)
                    && body["closed_commit_sha"] == given,
                "{task} with {links}: {status} {body}"
            );
        }
        Ok(())
    })
}

/// A closed task answers 200 and publishes again, but a SHA is still checked first.
#[test]
fn closing_a_closed_task_changes_nothing_and_still_publishes() -> Result<()> {
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        let (home, _) = Home::with_history(&client).await?;
        client
            .execute(
                "UPDATE tasks SET closed_at = '2026-01-02T00:00:00Z', closed_reason = 'done',
                        updated_at = '2026-01-02T00:00:00Z' WHERE id = $1::text::uuid",
                &[&BLOCKER],
            )
            .await?;
        let before = state(&client).await?;
        let publisher = probe(&url, CLOSED);
        let policy = Scripted::new(Policy::Block);
        let mut router = homed_router(
            pool,
            publisher.clone(),
            Some(policy.clone()),
            home.0.clone(),
        )
        .await?;
        let case = recording!("tasks_http_close_already_closed_with_sha");
        let actual = close(&mut router, BLOCKER, body_of(&case)).await?;
        answered(&case, &actual, &publisher, 1, "task_closed", BLOCKER)?;
        let unchanged = &case["response"]["body"];
        ensure!(
            ["closed_commit_sha", "commits", "closed_at", "updated_at"]
                .iter()
                .all(|name| actual.1[name] == unchanged[name]),
            "closed again: {}",
            actual.1
        );
        ensure!(state(&client).await? == before, "a closed task changed");

        let invalid = recording!("tasks_http_close_invalid_sha");
        for task in [BLOCKER, CHILD] {
            let actual = close(&mut router, task, body_of(&invalid)).await?;
            refused(
                &client,
                &before,
                &publisher,
                1,
                &format!("invalid SHA on {task}"),
                actual,
                recorded(&invalid),
            )
            .await?;
        }
        ensure!(policy.seen().is_empty(), "the policy ran");
        Ok(())
    })
}

/// Source-derived: `_checkout_http_error` answers 409 with the error's name and text.
#[test]
fn a_commit_without_a_local_checkout_is_a_conflict() -> Result<()> {
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        let home = Home::create()?;
        let before = state(&client).await?;
        let publisher = probe(&url, CLOSED);
        let mut router = homed_router(
            pool,
            publisher.clone(),
            Some(Scripted::new(Policy::Allow)),
            home.0.clone(),
        )
        .await?;
        let actual = close(&mut router, CHILD, Some(json!({"commit_sha": BASE}))).await?;
        let expected = (
            409,
            json!({"detail": {
                "error": "CheckoutNotFoundError",
                "message": format!("no checkout for machine {MACHINE} project {PROJECT}"),
            }}),
        );
        refused(
            &client,
            &before,
            &publisher,
            0,
            "no checkout",
            actual,
            expected,
        )
        .await
    })
}

#[test]
fn a_denied_close_changes_nothing() -> Result<()> {
    with_hub(async |client, pool, url| {
        let before = state(&client).await?;
        let publisher = probe(&url, CLOSED);
        let blocked = recording!("tasks_http_close_closure_rule_block");
        let policy = Scripted::new(Policy::Block);
        let mut router = bound_router(pool, publisher.clone(), Some(policy.clone())).await?;
        let actual = close(&mut router, CHILD, body_of(&blocked)).await?;
        refused(
            &client,
            &before,
            &publisher,
            0,
            "blocked close",
            actual,
            recorded(&blocked),
        )
        .await?;
        ensure!(policy.seen().len() == 1, "the policy did not decide");
        Ok(())
    })
}

/// Native only: Python evaluates in process. No decision exists, so the caller may retry.
#[test]
fn an_unavailable_policy_answers_503_and_changes_nothing() -> Result<()> {
    let unavailable: [(&str, Option<Arc<dyn ClosureEvaluator>>); 2] = [
        ("failed", Some(Scripted::new(Policy::Fail))),
        ("unbound", None),
    ];
    for (label, evaluator) in unavailable {
        with_hub(async |client, pool, url| {
            let before = state(&client).await?;
            let publisher = probe(&url, CLOSED);
            let mut router = bound_router(pool, publisher.clone(), evaluator).await?;
            let (status, body) = close(&mut router, CHILD, None).await?;
            ensure!(
                status == StatusCode::SERVICE_UNAVAILABLE
                    && !body.to_string().contains("synthetic failure"),
                "{label} evaluator: {status} {body}"
            );
            ensure!(
                state(&client).await? == before
                    && publisher.publications.lock().unwrap().is_empty(),
                "{label} evaluator changed state or published"
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn missing_tasks_and_unusable_sessions_are_refused() -> Result<()> {
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        client
            .execute(
                "INSERT INTO sessions
                    (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ($1::text::uuid, 'foreign', $2::text::uuid, 'claude', $3::text::uuid, 1,
                    'active')",
                &[&FOREIGN_SESSION, &MACHINE, &FOREIGN_PROJECT],
            )
            .await?;
        let before = state(&client).await?;
        let publisher = probe(&url, CLOSED);
        let policy = Scripted::new(Policy::Allow);
        let mut router = bound_router(pool, publisher.clone(), Some(policy.clone())).await?;
        let missing = recording!("tasks_http_close_missing");
        let actual = close(&mut router, MISSING, body_of(&missing)).await?;
        refused(
            &client,
            &before,
            &publisher,
            0,
            "missing task",
            actual,
            substituted(&missing, MISSING),
        )
        .await?;
        // Source-derived: the session is resolved in the task's project, and a session of
        // another project gets `CrossProjectTaskForbidden`'s text.
        let cases = [
            ("", "Empty session reference"),
            (
                "#99",
                "Session #99 not found in project. #N refs are project-scoped; address a session \
                 in another project as '<project>#N' (project name or UUID) or by its full \
                 session UUID.",
            ),
            (FOREIGN_SESSION, "task_not_found"),
        ];
        for (session, text) in cases {
            let actual = close(&mut router, CHILD, Some(json!({"session_id": session}))).await?;
            let label = format!("session {session:?}");
            refused(
                &client,
                &before,
                &publisher,
                0,
                &label,
                actual,
                detail(text),
            )
            .await?;
        }
        ensure!(policy.seen().is_empty(), "the policy ran");
        Ok(())
    })
}

/// The recorded 121-character reason, then source-derived rows for `TaskCloseRequest`.
#[test]
fn close_bodies_are_validated_as_the_request_model_does() -> Result<()> {
    with_hub(async |client, pool, url| {
        let before = state(&client).await?;
        let publisher = probe(&url, CLOSED);
        let policy = Scripted::new(Policy::Allow);
        let mut router = bound_router(pool, publisher.clone(), Some(policy.clone())).await?;
        let long = recording!("tasks_http_close_reason_121_chars");
        let short = |name: &str, input: &str| {
            field(
                "string_too_short",
                name,
                "String should have at least 1 character",
                json!(input),
                Some(json!({"min_length": 1})),
            )
        };
        let not_text = |name: &str, input: Value| {
            field(
                "string_type",
                name,
                "Input should be a valid string",
                input,
                None,
            )
        };
        let cases = [
            (body_of(&long).unwrap_or_default(), waived(&long)?),
            (json!({"reason": ""}), short("reason", "")),
            (json!({"reason": null}), not_text("reason", Value::Null)),
            (json!({"commit_sha": ""}), short("commit_sha", "")),
            (json!({"commit_sha": "  "}), short("commit_sha", "  ")),
            (json!({"commit_sha": 7}), not_text("commit_sha", json!(7))),
            (json!({"session_id": 7}), not_text("session_id", json!(7))),
            // Whitespace passes the model; storage refuses it.
            (
                json!({"reason": "  "}),
                detail("Task close reason must be nonblank text of at most 120 characters"),
            ),
        ];
        for (body, expected) in cases {
            let label = body.to_string();
            let actual = close(&mut router, CHILD, Some(body)).await?;
            refused(&client, &before, &publisher, 0, &label, actual, expected).await?;
        }
        ensure!(policy.seen().is_empty(), "the policy ran");

        // The limit counts characters, null options are absent, and other fields are ignored.
        let reason = "é".repeat(120);
        let body = json!({
            "reason": reason, "commit_sha": null, "session_id": null, "synthetic": true,
        });
        let (status, body) = close(&mut router, CHILD, Some(body)).await?;
        ensure!(
            status == StatusCode::OK && body["closed_reason"] == reason,
            "120 characters: {status} {body}"
        );
        Ok(())
    })
}

/// The front door refuses a confined cookie on this route. The route refuses it too, before
/// it reads the body, and the session the body names makes no difference.
#[test]
fn a_confined_caller_is_refused_before_the_body_is_read() -> Result<()> {
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        let before = state(&client).await?;
        let publisher = probe(&url, CLOSED);
        let policy = Scripted::new(Policy::Allow);
        let mut router = bound_router(pool, publisher.clone(), Some(policy.clone())).await?;
        let bodies: [&[u8]; 3] = [
            b"{bad",
            br#"{"reason": "", "session_id": 7}"#,
            br##"{"session_id": "#2"}"##,
        ];
        for body in bodies {
            let confined = Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: "lifecycle-user".into(),
                project_id: PROJECT.into(),
                session_id: Some(HOLDER.into()),
                run_id: None,
                expires_at: i64::MAX,
            }));
            let json = Some("application/json");
            let (status, answer) =
                raw(&mut router, confined, CHILD, "close", json, body.to_vec()).await?;
            let label = String::from_utf8_lossy(body);
            ensure!(
                status == StatusCode::FORBIDDEN && answer["code"] == "route_not_permitted",
                "confined {label}: {status} {answer}"
            );
            ensure!(state(&client).await? == before, "{label} changed state");
        }
        ensure!(
            policy.seen().is_empty() && publisher.publications.lock().unwrap().is_empty(),
            "a confined close reached the policy or published"
        );
        Ok(())
    })
}

/// Python checks task protections only in the MCP tools. The operator moves protected tasks
/// through this route, so a session bound by them does not stop the close.
#[test]
fn a_protected_task_closes_for_a_session_bound_by_protections() -> Result<()> {
    with_hub(async |client, pool, url| {
        seed_sessions(&client).await?;
        let home = Home::create()?;
        home.register(
            &client,
            r#"{"task_protection_policy":{"labels":["synthetic-guard"]}}"#,
        )
        .await?;
        client
            .batch_execute(&format!(
                r#"UPDATE tasks SET labels = '["synthetic-guard"]'::jsonb WHERE id = '{CHILD}';
                   INSERT INTO session_variables (session_id, variables)
                   VALUES ('{HOLDER}', '{{"_agent_type": "synthetic-guarded"}}');
                   INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
                   VALUES (gen_random_uuid(), 'synthetic-guarded', TRUE,
                     '{{"respect_task_protections": true, "prompts": {{"agent": "Synthetic."}},
                       "workflows": {{"rule_selectors": {{}}}}}}', 'installed')"#
            ))
            .await?;
        let publisher = probe(&url, CLOSED);
        let policy = Scripted::new(Policy::Allow);
        let mut router = homed_router(
            pool,
            publisher.clone(),
            Some(policy.clone()),
            home.0.clone(),
        )
        .await?;
        let (status, body) = close(&mut router, CHILD, Some(json!({"session_id": HOLDER}))).await?;
        ensure!(status == StatusCode::OK, "protected close: {status} {body}");
        closed_as(&client, CHILD, &body, "done", Some(HOLDER)).await?;
        let seen = policy.seen();
        ensure!(
            seen.first()
                .is_some_and(|seen| seen["caller"]["definition"] == "synthetic-guarded"),
            "the named session did not select the policy: {seen:?}"
        );
        Ok(())
    })
}

#[test]
fn a_refused_publication_keeps_the_close_and_warns() -> Result<()> {
    with_hub(async |client, pool, url| {
        let publisher = probe(&url, "no_such_relation");
        let mut router = family_router(pool, publisher).await?;
        let (status, body) = close(&mut router, CHILD, None).await?;
        ensure!(
            status == StatusCode::OK
                && body["warnings"]
                    == json!([{"source": "broadcast", "error": "Task event publication failed"}]),
            "refused publication answered {status} {body}"
        );
        closed_as(&client, CHILD, &body, "done", None).await
    })
}

#[test]
fn a_pool_with_one_free_connection_completes_a_close() -> Result<()> {
    with_hub(async |client, _pool, url| {
        seed_sessions(&client).await?;
        let (home, _) = Home::with_history(&client).await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-close-pool-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        let held = pool.get().await?;
        let publisher = probe(&url, CLOSED);
        let policy = Scripted::new(Policy::Allow);
        let mut router = homed_router(pool, publisher, Some(policy), home.0.clone()).await?;
        let body = json!({"commit_sha": BASE, "session_id": HOLDER});
        let (status, body) = tokio::time::timeout(
            Duration::from_secs(20),
            close(&mut router, CHILD, Some(body)),
        )
        .await??;
        ensure!(
            status == StatusCode::OK && body["closed_commit_sha"] == BASE,
            "close with one free connection answered {status} {body}"
        );
        drop(held);
        Ok(())
    })
}
