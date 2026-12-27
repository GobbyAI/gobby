//! Commit-link authority: path ownership (pure), claim authority and auto-link admission
//! (hub-backed; skipped without `DATABASE_URL`, like every gtasks hub test).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use serde_json::{Map, Value, json};
use tokio_postgres::Client;

use super::super::test_support::{
    CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, ROOT, with_database_url,
};
use super::super::{AutoLinkRequest, CommitError};
use super::*;

pub(super) const MACHINE: &str = "30000000-0000-4000-8000-000000000001";
const OTHER_MACHINE: &str = "30000000-0000-4000-8000-000000000002";
pub(super) const OWNER: &str = "40000000-0000-4000-8000-000000000001";
pub(super) const CALLER: &str = "40000000-0000-4000-8000-000000000002";
pub(super) const ENDED: &str = "40000000-0000-4000-8000-000000000003";
const ELSEWHERE: &str = "40000000-0000-4000-8000-000000000004";
const FOREIGN_SESSION: &str = "40000000-0000-4000-8000-000000000005";
const FENCE: &str = "commit-authority-test";

pub(super) fn refusal<T: std::fmt::Debug>(
    result: Result<T, CommitError>,
) -> (&'static str, String) {
    let (code, message, _) = refusal_with_details(result);
    (code, message)
}

fn refusal_with_details<T: std::fmt::Debug>(
    result: Result<T, CommitError>,
) -> (&'static str, String, Option<Value>) {
    match result {
        Err(CommitError::Refused {
            code,
            message,
            details,
        }) => (code, message, details),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

// --- path ownership: assert_task_edit_paths_available ----------------------------------

const REPO: &str = "/gobby-authority-fixture/repo";
const OTHER_REPO: &str = "/gobby-authority-fixture/other";

/// The claim owner holds `TASK` and `OTHER`; `OTHER` has live edits in two checkouts.
fn owner_variables() -> Map<String, Value> {
    let Value::Object(map) = json!({
        "claimed_tasks": {"task-a": "#1", "task-b": "#2"},
        "task_live_edit_starts": {
            "task-a": {REPO: {"src/own.rs": 100.0}},
            "task-b": {
                REPO: {"src/shared": 200.0, "docs/notes.md": 300.0},
                OTHER_REPO: {"elsewhere.rs": 50.0},
            },
        },
    }) else {
        unreachable!()
    };
    map
}

#[test]
fn ownership_admits_paths_no_other_claim_holds() {
    let variables = owner_variables();
    let paths = set(&["src/own.rs", "README.md"]);
    assert!(commit_paths_available(&variables, "task-a", &paths, Some(REPO), None).is_ok());
    assert!(
        commit_paths_available(&variables, "task-a", &BTreeSet::new(), Some(REPO), None).is_ok()
    );
    assert!(commit_paths_available(&Map::new(), "task-a", &paths, Some(REPO), None).is_ok());
}

#[test]
fn ownership_ignores_the_task_itself() {
    let variables = owner_variables();
    let paths = set(&["src/shared/mod.rs", "docs/notes.md"]);
    assert!(commit_paths_available(&variables, "task-b", &paths, Some(REPO), None).is_ok());
}

#[test]
fn ownership_refuses_live_overlap_with_python_text() {
    let variables = owner_variables();
    // A directory entry covers its descendants; the refusal names the owned entries.
    let paths = set(&["src/shared/mod.rs", "docs/notes.md", "src/own.rs"]);
    let (code, message) = overlap_refusal(commit_paths_available(
        &variables,
        "task-a",
        &paths,
        Some(REPO),
        None,
    ));
    assert_eq!(code, COMMIT_PATHS);
    assert_eq!(
        message,
        "Cannot link or close this commit; split changes by task. Paths docs/notes.md, \
         src/shared are live-attributed to #2; select #2 with claim_task or finish that task \
         before editing them."
    );
    // A path boundary: `src/sharedfoo` is not under `src/shared`.
    assert!(
        commit_paths_available(
            &variables,
            "task-a",
            &set(&["src/sharedfoo"]),
            Some(REPO),
            None
        )
        .is_ok()
    );
}

fn overlap_refusal(result: Result<(), LivePathConflict>) -> (&'static str, String) {
    refusal(result.map_err(|conflict| commit_path_refusal(&conflict.to_string())))
}

#[test]
fn ownership_scopes_live_paths_to_the_checkout() {
    let variables = owner_variables();
    let paths = set(&["elsewhere.rs"]);
    assert!(commit_paths_available(&variables, "task-a", &paths, Some(REPO), None).is_ok());
    let (code, message) = overlap_refusal(commit_paths_available(
        &variables, "task-a", &paths, None, None,
    ));
    assert_eq!(code, COMMIT_PATHS);
    assert!(
        message.contains("Paths elsewhere.rs are live-attributed to #2"),
        "{message}"
    );
    // A root edit (`.`) covers every path of its checkout.
    let Value::Object(root_edit) = json!({
        "claimed_tasks": {"task-a": "#1", "task-c": "#3"},
        "task_live_edit_starts": {"task-c": {REPO: {".": 10.0}}},
    }) else {
        unreachable!()
    };
    let (_, message) = overlap_refusal(commit_paths_available(
        &root_edit,
        "task-a",
        &set(&["any/file.rs"]),
        Some(REPO),
        None,
    ));
    assert!(
        message.contains("Paths . are live-attributed to #3"),
        "{message}"
    );
}

#[test]
fn ownership_admits_an_edit_begun_a_full_second_after_the_commit() {
    let variables = owner_variables();
    let paths = set(&["docs/notes.md"]);
    let after: BTreeMap<String, f64> = [("docs/notes.md".to_owned(), 299.0)].into();
    assert!(commit_paths_available(&variables, "task-a", &paths, Some(REPO), Some(&after)).is_ok());
    // Same second: the order is unproven, so the overlap stands.
    let same: BTreeMap<String, f64> = [("docs/notes.md".to_owned(), 299.5)].into();
    let (code, _) = overlap_refusal(commit_paths_available(
        &variables,
        "task-a",
        &paths,
        Some(REPO),
        Some(&same),
    ));
    assert_eq!(code, COMMIT_PATHS);
    // A path with no commit time keeps its overlap.
    let none: BTreeMap<String, f64> = BTreeMap::new();
    assert!(commit_paths_available(&variables, "task-a", &paths, Some(REPO), Some(&none)).is_err());
}

// --- hub fixture ------------------------------------------------------------------------

pub(super) struct Fixture {
    pub(super) client: Client,
    pub(super) pool: Pool,
    pub(super) checkout: PathBuf,
    pub(super) outside: PathBuf,
}

impl Fixture {
    pub(super) fn tool(&self, caller: Option<ToolCaller>, session: &str) -> ToolContext {
        ToolContext {
            session_id: Some(session.to_owned()),
            project_id: Some(PROJECT.to_owned()),
            caller,
            machine_id: Some(MACHINE.to_owned()),
            ..ToolContext::default()
        }
    }

    /// A sessionless call the front door verified, in the project it dispatched.
    pub(super) fn operator(&self, caller: ToolCaller, project: &str) -> ToolContext {
        ToolContext {
            project_id: Some(project.to_owned()),
            caller: Some(caller),
            machine_id: Some(MACHINE.to_owned()),
            ..ToolContext::default()
        }
    }

    /// Make [`Self::outside`] the other project's checkout on this machine.
    pub(super) async fn register_foreign_checkout(&self) -> Result<()> {
        self.client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[
                    &MACHINE,
                    &FOREIGN_PROJECT,
                    &self.outside.to_str().expect("utf-8 temp path"),
                ],
            )
            .await?;
        Ok(())
    }
}

pub(super) fn operator_kinds() -> [ToolCaller; 2] {
    [
        ToolCaller::ApiKey {
            user_id: "u".into(),
        },
        ToolCaller::Browser {
            user_id: "u".into(),
        },
    ]
}

pub(super) fn session_caller(session: &str, project: &str) -> ToolCaller {
    ToolCaller::Session {
        session_id: session.to_owned(),
        user_id: None,
        project_id: project.to_owned(),
    }
}

#[cfg(unix)]
#[test]
fn checkout_root_normalization_matches_filesystem_order() -> Result<()> {
    let root = temp_dir("path-normalization")?;
    let archive = root.join("archive");
    let current = archive.join("current");
    std::fs::create_dir_all(&current)?;
    let alias = root.join("latest");
    std::os::unix::fs::symlink(&current, &alias)?;

    let reference = alias.join("..");
    let existing = std::fs::canonicalize(&reference)?;
    let normalized = normalize_checkout_root(reference.to_str().expect("fixture path is UTF-8"));
    let missing = root.join("future").join("checkout");
    let normalized_missing =
        normalize_checkout_root(missing.to_str().expect("fixture path is UTF-8"));
    std::fs::remove_dir_all(root)?;

    assert_eq!(normalized_missing.as_deref(), missing.to_str());
    assert_eq!(normalized.as_deref(), existing.to_str());
    Ok(())
}

#[cfg(unix)]
#[test]
fn checkout_root_normalization_follows_dangling_symlink() -> Result<()> {
    let root = temp_dir("path-dangling")?;
    let target = root.join("gone").join("leaf");
    std::os::unix::fs::symlink(&target, root.join("dangling"))?;

    let reference = root.join("dangling").join("child");
    let normalized = normalize_checkout_root(reference.to_str().expect("fixture path is UTF-8"));
    std::fs::remove_dir_all(root)?;

    assert_eq!(normalized.as_deref(), target.join("child").to_str());
    Ok(())
}

#[cfg(unix)]
#[test]
fn checkout_root_normalization_keeps_symlink_loop_spelling() -> Result<()> {
    let root = temp_dir("path-loop")?;
    let (first, second) = (root.join("a"), root.join("b"));
    std::os::unix::fs::symlink(&second, &first)?;
    std::os::unix::fs::symlink(&first, &second)?;

    let normalized = normalize_checkout_root(first.to_str().expect("fixture path is UTF-8"));
    std::fs::remove_dir_all(root)?;

    assert_eq!(normalized.as_deref(), first.to_str());
    Ok(())
}

#[cfg(unix)]
#[test]
fn checkout_root_normalization_reuses_finished_link_resolution() -> Result<()> {
    let root = temp_dir("path-relink")?;
    std::os::unix::fs::symlink(Path::new("missing").join("leaf"), root.join("link"))?;

    let reference = root.join("link/../../link/child");
    let normalized = normalize_checkout_root(reference.to_str().expect("fixture path is UTF-8"));
    std::fs::remove_dir_all(&root)?;

    let expected = root.join("missing").join("leaf").join("child");
    assert_eq!(normalized.as_deref(), expected.to_str());
    Ok(())
}

fn temp_dir(label: &str) -> Result<PathBuf> {
    let path = std::env::temp_dir().join(format!("gobby-commit-{label}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path)?;
    Ok(std::fs::canonicalize(path)?)
}

fn request<'a>(
    session: &'a str,
    task: Option<&'a str>,
    cwd: Option<&'a Path>,
) -> AutoLinkRequest<'a> {
    AutoLinkRequest {
        session_id: session,
        project_id: PROJECT,
        machine_id: MACHINE,
        task_id: task,
        since: None,
        cwd,
    }
}

pub(super) fn with_fixture(test: impl AsyncFnOnce(Fixture) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        let checkout = temp_dir("checkout")?;
        let outside = temp_dir("outside")?;
        client
            .execute(
                "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&FENCE],
            )
            .await?;
        client
            .batch_execute(&format!(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'commit-authority@example.invalid', 'authority', 'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id)
                 SELECT m.id, owner.id FROM owner,
                    (VALUES ('{MACHINE}'::uuid), ('{OTHER_MACHINE}'::uuid)) AS m(id);
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('{OWNER}', 'owner', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                        ('{CALLER}', 'caller', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active'),
                        ('{ENDED}', 'ended', '{MACHINE}', 'claude', '{PROJECT}', 3, 'expired'),
                        ('{ELSEWHERE}', 'elsewhere', '{OTHER_MACHINE}', 'claude', '{PROJECT}', 4, 'active'),
                        ('{FOREIGN_SESSION}', 'foreign', '{MACHINE}', 'claude', '{FOREIGN_PROJECT}', 1, 'active');"
            ))
            .await?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[
                    &MACHINE,
                    &PROJECT,
                    &checkout.to_str().expect("utf-8 temp path"),
                ],
            )
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-claim-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        let fixture = Fixture {
            client,
            pool,
            checkout: checkout.clone(),
            outside: outside.clone(),
        };
        let result = test(fixture).await;
        let _ = std::fs::remove_dir_all(&checkout);
        let _ = std::fs::remove_dir_all(&outside);
        result
    })
}

pub(super) async fn claim(client: &Client, task: &str, session: &str) -> Result<()> {
    client
        .execute(
            "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
            &[&task, &session],
        )
        .await?;
    Ok(())
}

async fn agent_run(
    client: &Client,
    parent: &str,
    child: &str,
    task: &str,
    status: &str,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                status, prompt, task_id)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, 'codex',
                $4, 'fixture', $5::text::uuid)",
            &[&MACHINE, &parent, &child, &status, &task],
        )
        .await?;
    Ok(())
}

async fn authority(pool: &Pool, task: &str, caller: Option<&str>) -> Result<(), CommitError> {
    authority_as(pool, task, ClaimActor::Caller(caller.map(str::to_owned))).await
}

async fn authority_as(pool: &Pool, task: &str, actor: ClaimActor) -> Result<(), CommitError> {
    let task = task.to_owned();
    pool.transaction(None, async move |tx| {
        require_claim_authority(tx, &task, &actor, "link_commit").await
    })
    .await
}

// --- claim authority: require_claim_authority ------------------------------------------

#[test]
fn claim_authority_admits_unclaimed_owner_and_delegation() -> Result<()> {
    with_fixture(async |fx| {
        // Unclaimed: open to any caller, a session-less one included.
        authority(&fx.pool, ROOT, None).await?;
        authority(&fx.pool, ROOT, Some(CALLER)).await?;
        claim(&fx.client, ROOT, OWNER).await?;
        authority(&fx.pool, ROOT, Some(OWNER)).await?;
        // Delegation lineage, either direction, while the run is pending or running.
        agent_run(&fx.client, OWNER, CALLER, ROOT, "running").await?;
        authority(&fx.pool, ROOT, Some(CALLER)).await?;
        claim(&fx.client, CHILD, CALLER).await?;
        agent_run(&fx.client, OWNER, CALLER, CHILD, "pending").await?;
        authority(&fx.pool, CHILD, Some(OWNER)).await?;
        // Operator holds claim authority over any task (Q13b); the daemon lane runs no
        // claim check, so both pass a task another session holds.
        authority_as(&fx.pool, ROOT, ClaimActor::Operator).await?;
        authority_as(&fx.pool, ROOT, ClaimActor::DaemonLane).await?;
        Ok(())
    })
}

#[test]
fn claim_authority_refuses_a_claimed_task_without_session() -> Result<()> {
    with_fixture(async |fx| {
        claim(&fx.client, ROOT, OWNER).await?;
        let (code, message, details) = refusal_with_details(authority(&fx.pool, ROOT, None).await);
        assert_eq!(code, SESSION_REQUIRED);
        assert_eq!(details, Some(json!({"claimed_by": OWNER})));
        assert_eq!(
            message,
            format!(
                "Cannot link_commit: task #1 is claimed by session '{OWNER}' and no session \
                 context is available."
            )
        );
        Ok(())
    })
}

#[test]
fn claim_authority_refuses_a_foreign_claim() -> Result<()> {
    with_fixture(async |fx| {
        claim(&fx.client, ROOT, OWNER).await?;
        // A finished run and a run for another task grant nothing.
        agent_run(&fx.client, OWNER, CALLER, ROOT, "completed").await?;
        agent_run(&fx.client, OWNER, CALLER, CHILD, "running").await?;
        let (code, message, details) =
            refusal_with_details(authority(&fx.pool, ROOT, Some(CALLER)).await);
        assert_eq!(code, TASK_CLAIM_CONFLICT);
        assert_eq!(
            details,
            Some(json!({"claimed_by": OWNER, "message": SANCTIONED_PATH}))
        );
        assert_eq!(
            message,
            format!("Cannot link_commit: task #1 is claimed by session '{OWNER}'.")
        );
        Ok(())
    })
}

// --- auto-link admission: authorize_auto_link ------------------------------------------

#[test]
fn session_end_hook_scans_the_project_checkout() -> Result<()> {
    with_fixture(async |fx| {
        let admitted = authorize_auto_link(
            &fx.client,
            Actor::HookSessionEnd,
            &request(ENDED, None, None),
        )
        .await?;
        assert_eq!(admitted.project_id, PROJECT);
        assert_eq!(admitted.project_name, "seed-primary");
        assert_eq!(admitted.task, None);
        assert_eq!(admitted.claim_actor, ClaimActor::DaemonLane);
        assert_eq!(std::fs::canonicalize(&admitted.cwd)?, fx.checkout);
        // The event's checkout, validated, inside the registered root.
        let nested = fx.checkout.join("crates");
        std::fs::create_dir(&nested)?;
        let admitted = authorize_auto_link(
            &fx.client,
            Actor::HookSessionEnd,
            &request(ENDED, None, Some(&nested)),
        )
        .await?;
        assert_eq!(std::fs::canonicalize(&admitted.cwd)?, nested);
        Ok(())
    })
}

#[test]
fn session_end_hook_refuses_what_its_event_cannot_carry() -> Result<()> {
    with_fixture(async |fx| {
        let hook = Actor::HookSessionEnd;
        let (code, message) =
            refusal(authorize_auto_link(&fx.client, hook, &request(ENDED, Some("#1"), None)).await);
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(message, "The session-end auto-link takes no task filter.");
        let (code, message) = refusal(
            authorize_auto_link(&fx.client, hook, &request(FOREIGN_SESSION, None, None)).await,
        );
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(
            message,
            format!("Session {FOREIGN_SESSION} does not belong to project {PROJECT}.")
        );
        let unknown = "40000000-0000-4000-8000-0000000000ff";
        let (code, message) =
            refusal(authorize_auto_link(&fx.client, hook, &request(unknown, None, None)).await);
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(message, format!("Session {unknown} not found."));
        let (code, message) =
            refusal(authorize_auto_link(&fx.client, hook, &request(ELSEWHERE, None, None)).await);
        assert_eq!(code, MACHINE_MISMATCH);
        assert_eq!(
            message,
            format!(
                "Project_checkout {PROJECT} belongs to machine {OTHER_MACHINE}, not current \
                 machine {MACHINE}"
            )
        );
        let (code, message) = refusal(
            authorize_auto_link(&fx.client, hook, &request(ENDED, None, Some(&fx.outside))).await,
        );
        assert_eq!(code, REPO_PATH);
        assert_eq!(
            message,
            "project_path is not a registered project repository"
        );
        Ok(())
    })
}

#[test]
fn external_calls_without_operator_standing_take_no_project_scan() -> Result<()> {
    with_fixture(async |fx| {
        // A verified session, a key or browser call naming one (a Session principal, never
        // Operator: tasks-family.md "Principals"), and a call with no verified caller.
        let [key, browser] = operator_kinds();
        for kind in [
            Some(session_caller(CALLER, PROJECT)),
            Some(key),
            Some(browser),
            None,
        ] {
            let ctx = fx.tool(kind, CALLER);
            let (code, message) = refusal(
                authorize_auto_link(
                    &fx.client,
                    Actor::External(&ctx),
                    &request(CALLER, None, None),
                )
                .await,
            );
            assert_eq!(code, COORDINATOR_LANE);
            assert_eq!(
                message,
                "Cannot auto_link_commits: a project-wide scan is coordinator-lane only, and no \
                 verified coordinator capability is available."
            );
        }
        // Daemon-owned work reaches no lane here, with a session or without one.
        let launched = ToolCaller::DaemonOwned {
            launcher: gobby_core::mcp::LauncherScope::unbound(),
        };
        let ctx = fx.tool(Some(launched.clone()), CALLER);
        let (code, message) = refusal(
            authorize_auto_link(
                &fx.client,
                Actor::External(&ctx),
                &request(CALLER, None, None),
            )
            .await,
        );
        assert_eq!(code, CALLER_REQUIRED);
        assert_eq!(message, "auto_link_commits needs a verified caller.");
        // Sessionless daemon-owned work is not the plan's Daemon principal either, on a
        // scan or a task filter.
        let ctx = fx.operator(launched, PROJECT);
        for task in [None, Some("#2")] {
            let (code, _) = refusal(
                authorize_auto_link(
                    &fx.client,
                    Actor::External(&ctx),
                    &request(CALLER, task, None),
                )
                .await,
            );
            assert_eq!(code, CALLER_REQUIRED);
        }
        Ok(())
    })
}

#[test]
fn operator_scans_the_project_its_call_was_dispatched_to() -> Result<()> {
    with_fixture(async |fx| {
        for kind in operator_kinds() {
            let ctx = fx.operator(kind.clone(), PROJECT);
            let admitted = authorize_auto_link(
                &fx.client,
                Actor::External(&ctx),
                &request(CALLER, None, None),
            )
            .await?;
            assert_eq!(admitted.project_id, PROJECT);
            assert_eq!(admitted.project_name, "seed-primary");
            assert_eq!(admitted.task, None);
            assert_eq!(admitted.claim_actor, ClaimActor::Operator);
            assert_eq!(std::fs::canonicalize(&admitted.cwd)?, fx.checkout);
            // The checkout is still validated: no path outside the registered roots.
            let (code, message) = refusal(
                authorize_auto_link(
                    &fx.client,
                    Actor::External(&ctx),
                    &request(CALLER, None, Some(&fx.outside)),
                )
                .await,
            );
            assert_eq!(code, REPO_PATH);
            assert_eq!(
                message,
                "project_path is not a registered project repository"
            );
            // The dispatched project bounds the scan; a request field cannot widen it.
            let elsewhere = fx.operator(kind.clone(), FOREIGN_PROJECT);
            let (code, message) = refusal(
                authorize_auto_link(
                    &fx.client,
                    Actor::External(&elsewhere),
                    &request(CALLER, None, None),
                )
                .await,
            );
            assert_eq!(code, SCOPE_MISMATCH);
            assert_eq!(
                message,
                format!("Verified project {FOREIGN_PROJECT} cannot act in project {PROJECT}.")
            );
            // No dispatched project proves no scope.
            let unscoped = ToolContext {
                project_id: None,
                ..fx.operator(kind, PROJECT)
            };
            let (code, _) = refusal(
                authorize_auto_link(
                    &fx.client,
                    Actor::External(&unscoped),
                    &request(CALLER, None, None),
                )
                .await,
            );
            assert_eq!(code, CALLER_REQUIRED);
        }
        Ok(())
    })
}

#[test]
fn claimed_capabilities_without_a_resolver_grant_nothing() -> Result<()> {
    with_fixture(async |fx| {
        claim(&fx.client, ROOT, OWNER).await?;
        // The caller's session names a definition and its call names a coordinator
        // principal and intent; with no capability resolver none of it is a grant.
        fx.client
            .execute(
                "INSERT INTO session_variables(session_id, variables)
                 VALUES ($1::text::uuid, $2)",
                &[&CALLER, &json!({"_agent_type": "synthetic-claim-manager"})],
            )
            .await?;
        let ctx = ToolContext {
            principal: Some("coordinator".into()),
            intent: Some("coordinate_tasks".into()),
            ..fx.tool(Some(session_caller(CALLER, PROJECT)), CALLER)
        };
        let (code, _) = refusal(
            authorize_auto_link(
                &fx.client,
                Actor::External(&ctx),
                &request(CALLER, None, None),
            )
            .await,
        );
        assert_eq!(code, COORDINATOR_LANE);
        let (code, _) = refusal(
            authorize_auto_link(
                &fx.client,
                Actor::External(&ctx),
                &request(CALLER, Some("#1"), None),
            )
            .await,
        );
        assert_eq!(code, TASK_CLAIM_CONFLICT);
        Ok(())
    })
}

#[test]
fn external_scope_comes_from_the_verified_caller() -> Result<()> {
    with_fixture(async |fx| {
        // The verified session must be the session the request acts for.
        let other = fx.tool(Some(session_caller(OWNER, PROJECT)), CALLER);
        let (code, message) = refusal(
            authorize_auto_link(
                &fx.client,
                Actor::External(&other),
                &request(CALLER, Some("#1"), None),
            )
            .await,
        );
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(
            message,
            format!("Verified session {OWNER} cannot act for session {CALLER}.")
        );
        // The verified project must be the request's.
        let foreign = fx.tool(Some(session_caller(CALLER, FOREIGN_PROJECT)), CALLER);
        let (code, message) = refusal(
            authorize_auto_link(
                &fx.client,
                Actor::External(&foreign),
                &request(CALLER, Some("#1"), None),
            )
            .await,
        );
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(
            message,
            format!("Verified project {FOREIGN_PROJECT} cannot act in project {PROJECT}.")
        );
        // A task UUID resolves in any project; the task's own project selects the checkout.
        fx.register_foreign_checkout().await?;
        let caller = fx.tool(Some(session_caller(CALLER, PROJECT)), CALLER);
        let admitted = authorize_auto_link(
            &fx.client,
            Actor::External(&caller),
            &request(CALLER, Some(FOREIGN), None),
        )
        .await?;
        assert_eq!(std::fs::canonicalize(&admitted.cwd)?, fx.outside);
        assert_eq!(admitted.task.map(|task| task.id), Some(FOREIGN.into()));
        // A session on another machine, dispatched consistently with its record, still
        // cannot select this machine's checkout.
        let away = ToolContext {
            machine_id: Some(OTHER_MACHINE.to_owned()),
            ..fx.tool(Some(session_caller(ELSEWHERE, PROJECT)), ELSEWHERE)
        };
        let (code, message) = refusal(
            authorize_auto_link(
                &fx.client,
                Actor::External(&away),
                &request(ELSEWHERE, Some("#1"), None),
            )
            .await,
        );
        assert_eq!(code, MACHINE_MISMATCH);
        assert_eq!(
            message,
            format!(
                "Project_checkout {PROJECT} belongs to machine {OTHER_MACHINE}, not current \
                 machine {MACHINE}"
            )
        );
        Ok(())
    })
}

#[test]
fn external_session_scope_agrees_with_its_record_and_dispatch() -> Result<()> {
    with_fixture(async |fx| {
        const UNKNOWN: &str = "40000000-0000-4000-8000-0000000000ff";
        let verified = |session: &str| fx.tool(Some(session_caller(session, PROJECT)), session);
        async fn refused_with(
            fx: &Fixture,
            ctx: &ToolContext,
            session: &str,
            task: Option<&str>,
        ) -> (&'static str, String) {
            refusal(
                authorize_auto_link(
                    &fx.client,
                    Actor::External(ctx),
                    &request(session, task, None),
                )
                .await,
            )
        }
        // Absent dispatcher scope proves nothing, even for an unclaimed task.
        let strips: [fn(&mut ToolContext); 3] = [
            |ctx| ctx.session_id = None,
            |ctx| ctx.project_id = None,
            |ctx| ctx.machine_id = None,
        ];
        for strip in strips {
            let mut ctx = verified(CALLER);
            strip(&mut ctx);
            let (code, message) = refused_with(&fx, &ctx, CALLER, Some("#2")).await;
            assert_eq!(code, CALLER_REQUIRED);
            assert_eq!(message, "auto_link_commits needs a verified caller.");
        }
        // The dispatcher's session and project must be the verified ones.
        let ctx = ToolContext {
            session_id: Some(OWNER.to_owned()),
            ..verified(CALLER)
        };
        let (code, message) = refused_with(&fx, &ctx, CALLER, Some("#2")).await;
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(
            message,
            format!("Dispatched session {OWNER} is not verified session {CALLER}.")
        );
        let ctx = ToolContext {
            project_id: Some(FOREIGN_PROJECT.to_owned()),
            ..verified(CALLER)
        };
        let (code, message) = refused_with(&fx, &ctx, CALLER, Some("#2")).await;
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(
            message,
            format!("Dispatched project {FOREIGN_PROJECT} is not verified project {PROJECT}.")
        );
        // The verified session must be on record, in the verified project.
        let (code, message) = refused_with(&fx, &verified(UNKNOWN), UNKNOWN, Some("#2")).await;
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(message, format!("Session {UNKNOWN} not found."));
        let (code, message) =
            refused_with(&fx, &verified(FOREIGN_SESSION), FOREIGN_SESSION, Some("#2")).await;
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(
            message,
            format!("Session {FOREIGN_SESSION} does not belong to project {PROJECT}.")
        );
        // The dispatcher's machine must be the session's recorded machine; this holds
        // before any lane, so a scan is refused for it rather than for the lane.
        let ctx = ToolContext {
            machine_id: Some(OTHER_MACHINE.to_owned()),
            ..verified(CALLER)
        };
        for task in [Some("#2"), None] {
            let (code, message) = refused_with(&fx, &ctx, CALLER, task).await;
            assert_eq!(code, MACHINE_MISMATCH);
            assert_eq!(
                message,
                format!(
                    "Dispatched machine {OTHER_MACHINE} is not session {CALLER}'s machine \
                     {MACHINE}."
                )
            );
        }
        // A session recorded on another machine is refused on a scan too.
        let away = ToolContext {
            machine_id: Some(OTHER_MACHINE.to_owned()),
            ..verified(ELSEWHERE)
        };
        let (code, message) = refused_with(&fx, &away, ELSEWHERE, None).await;
        assert_eq!(code, MACHINE_MISMATCH);
        assert_eq!(
            message,
            format!(
                "Project_checkout {PROJECT} belongs to machine {OTHER_MACHINE}, not current \
                 machine {MACHINE}"
            )
        );
        // A consistent dispatch of an unclaimed task is admitted.
        let admitted = authorize_auto_link(
            &fx.client,
            Actor::External(&verified(CALLER)),
            &request(CALLER, Some("#2"), None),
        )
        .await?;
        assert_eq!(
            admitted.claim_actor,
            ClaimActor::Caller(Some(CALLER.to_owned()))
        );
        Ok(())
    })
}

#[test]
fn external_claim_authority_uses_the_verified_session() -> Result<()> {
    with_fixture(async |fx| {
        claim(&fx.client, ROOT, OWNER).await?;
        // A verified session that does not hold the claim is refused by it.
        let other = fx.tool(Some(session_caller(CALLER, PROJECT)), CALLER);
        let (code, message) = refusal(
            authorize_auto_link(
                &fx.client,
                Actor::External(&other),
                &request(CALLER, Some("#1"), None),
            )
            .await,
        );
        assert_eq!(code, TASK_CLAIM_CONFLICT);
        assert_eq!(
            message,
            format!("Cannot auto_link_commits: task #1 is claimed by session '{OWNER}'.")
        );
        // An agent bearer acts for the session its claims name.
        let agent = fx.tool(
            Some(ToolCaller::Agent {
                session_id: OWNER.to_owned(),
                user_id: None,
                project_id: PROJECT.to_owned(),
                agent_run_id: None,
            }),
            OWNER,
        );
        let admitted = authorize_auto_link(
            &fx.client,
            Actor::External(&agent),
            &request(OWNER, Some("#1"), None),
        )
        .await?;
        assert_eq!(
            admitted.claim_actor,
            ClaimActor::Caller(Some(OWNER.to_owned()))
        );
        // A key or browser call naming a session has that session's standing, and no more.
        for kind in operator_kinds() {
            let named = fx.tool(Some(kind.clone()), OWNER);
            let admitted = authorize_auto_link(
                &fx.client,
                Actor::External(&named),
                &request(OWNER, Some("#1"), None),
            )
            .await?;
            assert_eq!(
                admitted.claim_actor,
                ClaimActor::Caller(Some(OWNER.to_owned()))
            );
            let named = fx.tool(Some(kind), CALLER);
            let (code, _) = refusal(
                authorize_auto_link(
                    &fx.client,
                    Actor::External(&named),
                    &request(CALLER, Some("#1"), None),
                )
                .await,
            );
            assert_eq!(code, TASK_CLAIM_CONFLICT);
        }
        // No verified caller: an unclaimed task only, and a claim that lands between admission
        // and the write refuses there.
        let anonymous = fx.tool(None, CALLER);
        let admitted = authorize_auto_link(
            &fx.client,
            Actor::External(&anonymous),
            &request(CALLER, Some("#2"), None),
        )
        .await?;
        assert_eq!(admitted.claim_actor, ClaimActor::Caller(None));
        let task = admitted.task.expect("a named task").id;
        claim(&fx.client, &task, OWNER).await?;
        let (code, _) = refusal(authority_as(&fx.pool, &task, admitted.claim_actor).await);
        assert_eq!(code, SESSION_REQUIRED);
        for task in ["#1", "#2"] {
            let (code, _) = refusal(
                authorize_auto_link(
                    &fx.client,
                    Actor::External(&anonymous),
                    &request(CALLER, Some(task), None),
                )
                .await,
            );
            assert_eq!(code, SESSION_REQUIRED);
        }
        // A sessionless verified key or cookie is Operator: claim authority over #1.
        for kind in operator_kinds() {
            let operator = fx.operator(kind, PROJECT);
            let admitted = authorize_auto_link(
                &fx.client,
                Actor::External(&operator),
                &request(CALLER, Some("#1"), None),
            )
            .await?;
            assert_eq!(admitted.claim_actor, ClaimActor::Operator);
            assert_eq!(
                admitted.task.map(|task| task.display_ref),
                Some("#1".into())
            );
        }
        Ok(())
    })
}

#[test]
fn external_task_filter_resolves_refs_under_claim_authority() -> Result<()> {
    with_fixture(async |fx| {
        let caller = fx.tool(Some(session_caller(CALLER, PROJECT)), CALLER);
        let actor = Actor::External(&caller);
        let admitted =
            authorize_auto_link(&fx.client, actor, &request(CALLER, Some("1"), None)).await?;
        assert_eq!(
            admitted.task,
            Some(AuthorizedTask {
                id: ROOT.to_owned(),
                display_ref: "#1".to_owned(),
                accepted_refs: set(&["1", ROOT, "#1"]),
            })
        );
        assert_eq!(
            admitted.claim_actor,
            ClaimActor::Caller(Some(CALLER.to_owned()))
        );
        assert_eq!(std::fs::canonicalize(&admitted.cwd)?, fx.checkout);
        let (code, message) = refusal(
            authorize_auto_link(&fx.client, actor, &request(CALLER, Some("#999"), None)).await,
        );
        assert_eq!(code, INVALID_TASK);
        assert!(message.starts_with("Invalid task_id: "), "{message}");
        claim(&fx.client, ROOT, OWNER).await?;
        let (code, message) = refusal(
            authorize_auto_link(&fx.client, actor, &request(CALLER, Some("#1"), None)).await,
        );
        assert_eq!(code, TASK_CLAIM_CONFLICT);
        assert_eq!(
            message,
            format!("Cannot auto_link_commits: task #1 is claimed by session '{OWNER}'.")
        );
        let (code, message) = refusal(
            authorize_auto_link(
                &fx.client,
                actor,
                &request(CALLER, Some("#2"), Some(&fx.outside)),
            )
            .await,
        );
        assert_eq!(code, REPO_PATH);
        assert_eq!(
            message,
            "project_path is outside the task project repo and registered task/ancestor \
             worktree or clone paths"
        );
        Ok(())
    })
}

// --- discovered commits: assert_auto_link_commit_available -----------------------------

#[test]
fn discovered_commit_ownership_needs_proof_only_for_a_claimed_task() -> Result<()> {
    with_fixture(async |fx| {
        let checkout = fx.checkout.clone();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let check = |task: &'static str| {
            let checkout = checkout.clone();
            let pool = &fx.pool;
            async move {
                pool.transaction(None, async move |tx| {
                    auto_link_commit_available(tx, task, sha, &checkout).await
                })
                .await
            }
        };
        // Unclaimed: no Git call, so even a directory that is no repository admits.
        check(ROOT).await?;
        claim(&fx.client, ROOT, OWNER).await?;
        let (code, message) = refusal(check(ROOT).await);
        assert_eq!(code, COMMIT_PATHS);
        assert_eq!(
            message,
            "Cannot prove automatically discovered commit path ownership."
        );
        ensure!(fx.checkout.exists());
        Ok(())
    })
}

// --- HOOK-1 wrappers: admission, then the service ---------------------------------------

/// A Git repository in the fixture checkout, driven with no system or user configuration.
pub(super) struct CheckoutRepo {
    home: PathBuf,
    cwd: PathBuf,
}

impl CheckoutRepo {
    pub(super) fn init(cwd: &Path) -> Result<Self> {
        let home = temp_dir("git-home")?;
        std::fs::write(home.join("gitconfig"), "")?;
        let repo = Self {
            home,
            cwd: cwd.to_owned(),
        };
        repo.git(&["init", "-q", "-b", "trunk"], None)?;
        repo.git(&["config", "core.abbrev", "7"], None)?;
        Ok(repo)
    }

    fn environment(&self) -> Vec<(String, String)> {
        let home = self.home.display().to_string();
        vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_GLOBAL".into(), format!("{home}/gitconfig")),
            ("HOME".into(), home),
            ("GIT_AUTHOR_NAME".into(), "Fixture".into()),
            ("GIT_AUTHOR_EMAIL".into(), "fixture@example.invalid".into()),
            ("GIT_COMMITTER_NAME".into(), "Fixture".into()),
            (
                "GIT_COMMITTER_EMAIL".into(),
                "fixture@example.invalid".into(),
            ),
        ]
    }

    pub(super) fn git(&self, args: &[&str], date: Option<&str>) -> Result<String> {
        self.git_input(args, date, b"")
    }

    /// `git` with `input` on its standard input.
    pub(super) fn git_input(
        &self,
        args: &[&str],
        date: Option<&str>,
        input: &[u8],
    ) -> Result<String> {
        use std::io::Write as _;
        use std::process::Stdio;

        let mut command = std::process::Command::new("/usr/bin/git");
        command
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(self.environment())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(date) = date {
            command
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date);
        }
        let mut child = command.spawn()?;
        // Dropping the handle closes standard input.
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("fixture git has no standard input"))?
            .write_all(input)?;
        let output = child.wait_with_output()?;
        ensure!(
            output.status.success(),
            "fixture git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    pub(super) fn commit(&self, subject: &str, date: &str) -> Result<String> {
        self.git(
            &["commit", "-q", "--allow-empty", "-m", subject],
            Some(date),
        )?;
        self.git(&["rev-parse", "--short", "HEAD"], None)
    }

    pub(super) fn backend(&self) -> DaemonGit {
        DaemonGit::with_environment(self.environment())
    }
}

impl Drop for CheckoutRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

pub(super) async fn linked(client: &Client, task: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT COALESCE(commits, '[]'::jsonb) FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .try_get(0)?)
}

#[test]
fn session_end_wrapper_admits_then_links_the_event_checkout() -> Result<()> {
    with_fixture(async |fx| {
        let repo = CheckoutRepo::init(&fx.checkout)?;
        repo.commit("[seed-primary-#1] before", "2026-01-01T00:00:00Z")?;
        let after = repo.commit("[seed-primary-#2] after", "2026-01-03T00:00:00Z")?;
        let mut since = request(ENDED, None, None);
        since.since = Some("2026-01-02T00:00:00Z");
        let result = auto_link(&fx.pool, Actor::HookSessionEnd, &since, &repo.backend()).await?;
        assert_eq!(
            serde_json::to_value(&result)?,
            json!({
                "linked_tasks": {"#2": [&after]},
                "total_linked": 1, "skipped": 0, "skipped_refs": {},
            })
        );
        assert_eq!(linked(&fx.client, ROOT).await?, json!([]));
        assert_eq!(linked(&fx.client, CHILD).await?, json!([&after]));
        Ok(())
    })
}

#[test]
fn operator_wrapper_admits_then_links_the_dispatched_project() -> Result<()> {
    with_fixture(async |fx| {
        let repo = CheckoutRepo::init(&fx.checkout)?;
        let first = repo.commit("[seed-primary-#1] one", "2026-01-01T00:00:00Z")?;
        let [kind, _] = operator_kinds();
        let ctx = fx.operator(kind, PROJECT);
        let result = auto_link(
            &fx.pool,
            Actor::External(&ctx),
            &request(CALLER, None, None),
            &repo.backend(),
        )
        .await?;
        assert_eq!(
            serde_json::to_value(&result)?,
            json!({
                "linked_tasks": {"#1": [&first]},
                "total_linked": 1, "skipped": 0, "skipped_refs": {},
            })
        );
        assert_eq!(linked(&fx.client, ROOT).await?, json!([&first]));
        Ok(())
    })
}

#[test]
fn public_wrappers_refuse_by_actor_before_any_scan() -> Result<()> {
    with_fixture(async |fx| {
        let repo = CheckoutRepo::init(&fx.checkout)?;
        repo.commit("[seed-primary-#1] one", "2026-01-01T00:00:00Z")?;
        // The session-end lane takes no task filter.
        let (code, message) =
            refusal(auto_link_commits(&fx.pool, &request(ENDED, Some("#1"), None)).await);
        assert_eq!(code, SCOPE_MISMATCH);
        assert_eq!(message, "The session-end auto-link takes no task filter.");
        // The tool lane gives a call with no verified caller no project-wide scan.
        let anonymous = fx.tool(None, CALLER);
        let (code, _) = refusal(
            auto_link_session_commits(&fx.pool, &anonymous, &request(CALLER, None, None)).await,
        );
        assert_eq!(code, COORDINATOR_LANE);
        assert_eq!(linked(&fx.client, ROOT).await?, json!([]));
        Ok(())
    })
}
