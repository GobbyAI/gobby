//! What answers before creation starts: unavailable with no native answer, the
//! frozen-workspace refusals, machine ownership, and the HTTP route's claim and ref
//! validation.

use anyhow::{Context, Result};
use axum::http::Method;
use gobby_agents::CheckoutsFamily;
use gobby_core::domain_error::DomainErrorClass;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::route_family::{
    Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::world::{
    CHILD, Fixture, OWNER, PARENT, PROJECT, RUN, STRANGER, Setup, TASK, WORKTREE, api_key,
    machine_not_owned,
};

/// Nothing a create could have done happened: no remote-tracking ref, row, checkout or
/// effect.
async fn assert_nothing_created(fixture: &Fixture, before: &(Value, Value)) -> Result<()> {
    assert_eq!(&fixture.snapshot().await?, before, "state moved");
    assert!(
        !fixture.has_ref("refs/remotes/origin/remote-only")?,
        "a fetch ran"
    );
    assert!(
        !fixture.default_path("seat").exists(),
        "a checkout was made"
    );
    assert_eq!(fixture.created_id().await?, None, "a row was recorded");
    assert_eq!(fixture.calls(), Vec::new(), "an effect ran");
    Ok(())
}

fn assert_unavailable(answer: Result<Value, gobby_core::domain_error::DomainError>, label: &str) {
    assert!(
        matches!(&answer, Err(error) if error.class() == DomainErrorClass::Unavailable),
        "{label}: {answer:?}"
    );
}

/// A `provider` needs hook installers with no native equivalent: unavailable before any
/// effect, the origin fetch included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_is_unavailable_before_any_effect() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    tokio::task::block_in_place(|| fixture.seed_remote_only_branch())?;
    let before = fixture.snapshot().await?;
    for provider in ["claude", "codex", "droid"] {
        let answer = fixture
            .mcp_raw(
                PARENT,
                "create_worktree",
                &json!({"branch_name": "seat", "base_branch": "origin/remote-only", "provider": provider}),
            )
            .await;
        assert_unavailable(answer, provider);
    }
    assert_nothing_created(&fixture, &before).await
}

/// With no `CreateEffects` installed, both surfaces answer unavailable before any effect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_create_effects_is_unavailable_before_any_effect() -> Result<()> {
    let fixture = Fixture::open(Setup {
        effects: false,
        ..Setup::default()
    })
    .await?;
    tokio::task::block_in_place(|| fixture.seed_remote_only_branch())?;
    let before = fixture.snapshot().await?;
    let answer = fixture
        .mcp_raw(
            PARENT,
            "create_worktree",
            &json!({"branch_name": "seat", "base_branch": "origin/remote-only"}),
        )
        .await;
    assert_unavailable(answer, "MCP");
    let answer = fixture
        .http(
            api_key(),
            &json!({
                "project_id": PROJECT.to_string(),
                "branch_name": "seat",
                "base_branch": "origin/remote-only",
                "workspace_role": "client",
            }),
        )
        .await?;
    assert_eq!(answer["claimed"], true, "{answer}");
    assert_eq!(answer["status"], 503, "{answer}");
    assert_nothing_created(&fixture, &before).await
}

/// Python's frozen-workspace text (`agents/frozen_workspace.py:79-86`), with no backticks.
fn frozen(action: &str) -> Value {
    json!({
        "success": false,
        "error_code": "run_workspace_frozen",
        "error": format!(
            "{action} refused: agent run {RUN} has its gcode code-index overlay and SRT write \
             scope frozen at launch to the checkout it launched in. A workspace it creates or \
             claims mid-run stays outside both (gcode code_overlay_mismatch, writes denied). \
             Branch inside the bound workspace instead (git switch -c <branch> <base>), or ask \
             the launch owner to resume this session bound to the other workspace."
        ),
    })
}

/// A live run claiming a checkout it is not bound to gets Python's text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_frozen_refusal_matches_python_text() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    fixture.start_run("running").await?;
    let before = fixture.rows().await?;
    let answer = fixture
        .envelope(
            CHILD,
            "claim_worktree",
            &json!({"worktree_id": WORKTREE.to_string(), "session_id": CHILD.to_string()}),
        )
        .await;
    assert_eq!(answer, json!({"result": frozen("claim_worktree")}));
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

/// A live run creating a worktree for a task its own session claimed is refused before
/// any effect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_for_the_runs_own_claimed_task_is_frozen() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    fixture.start_run("running").await?;
    fixture
        .execute(
            "UPDATE tasks SET claimed_by_session_id = $1 WHERE id = $2",
            &[&CHILD, &TASK],
        )
        .await?;
    tokio::task::block_in_place(|| fixture.seed_remote_only_branch())?;
    let before = fixture.snapshot().await?;
    let answer = fixture
        .envelope(
            CHILD,
            "create_worktree",
            &json!({"branch_name": "seat", "base_branch": "origin/remote-only", "task_id": TASK.to_string()}),
        )
        .await;
    assert_eq!(answer, json!({"result": frozen("create_worktree")}));
    assert_nothing_created(&fixture, &before).await
}

/// The frozen refusal holds only when the task is claimed by the calling session and
/// that session has an active run; otherwise the create goes ahead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_is_not_frozen_without_an_own_claim_and_a_live_run() -> Result<()> {
    for (run_status, claimed_by) in [("running", PARENT), ("completed", CHILD)] {
        let fixture = Fixture::open_default().await?;
        fixture.start_run(run_status).await?;
        fixture
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $1 WHERE id = $2",
                &[&claimed_by, &TASK],
            )
            .await?;
        let answer = fixture
            .envelope(
                CHILD,
                "create_worktree",
                &json!({"branch_name": "seat", "task_id": TASK.to_string()}),
            )
            .await;
        let created = fixture.created_id().await?;
        let label = format!("run {run_status}, task claimed by {claimed_by}");
        assert!(
            created.is_some(),
            "{label}: no worktree was created: {answer}"
        );
        assert_eq!(
            answer["result"]["worktree_id"],
            json!(created.map(|id| id.to_string())),
            "{label}: {answer}"
        );
        assert_eq!(
            answer["result"]["event"]["task_id"],
            json!(TASK.to_string()),
            "{label}"
        );
    }
    Ok(())
}

/// The hub guard checks machine ownership before a `project_path` is probed: a caller
/// with no user, or one who does not own this machine, learns nothing about the path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_ownership_is_checked_before_project_path() -> Result<()> {
    let fixture = Fixture::open(Setup {
        machine_owner: STRANGER,
        ..Setup::default()
    })
    .await?;
    let before = fixture.snapshot().await?;
    let arguments = json!({"branch_name": "seat", "project_path": "/nonexistent/create-project"});
    let owner = ToolContext {
        project_id: Some(PROJECT.to_string()),
        caller: Some(ToolCaller::ApiKey {
            user_id: OWNER.to_string(),
        }),
        ..ToolContext::default()
    };
    for (label, context) in [
        ("no user", ToolContext::default()),
        ("stranger's machine", owner),
    ] {
        assert_eq!(
            fixture.registry_create(context, &arguments).await?,
            Ok(machine_not_owned()),
            "{label}"
        );
    }
    assert_nothing_created(&fixture, &before).await
}

/// `POST /api/source-control/worktrees` is claimed with the front-door admission the
/// other dormant checkout POSTs use.
#[test]
fn http_create_route_is_claimed_like_the_other_dormant_posts() {
    let family = CheckoutsFamily::new();
    let claims = <CheckoutsFamily as RouteFamily<()>>::route_claims(&family);
    let expected = RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact("/api/source-control/worktrees"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    };
    assert!(claims.contains(&expected), "{claims:?}");
}

/// Python's `_validate_git_ref` refuses a bad branch or base with 400 before any Git, and
/// before the project lookup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_ref_validation_refuses_before_git() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let before = fixture.snapshot().await?;
    for (param, value) in [
        ("branch_name", "-x"),
        ("branch_name", "a..b"),
        ("branch_name", "bad ref"),
        ("base_branch", "-x"),
        ("base_branch", "a..b"),
        ("base_branch", "bad ref"),
    ] {
        for project in [PROJECT, Uuid::new_v4()] {
            let mut body = json!({
                "project_id": project.to_string(),
                "branch_name": "seat",
                "workspace_role": "client",
            });
            body[param] = json!(value);
            let answer = fixture.http(api_key(), &body).await?;
            assert_eq!(
                answer,
                json!({
                    "claimed": true,
                    "status": 400,
                    "body": {"detail": format!("Invalid git ref for {param}: '{value}'")},
                }),
                "{body}"
            );
        }
    }
    assert_eq!(fixture.snapshot().await?, before);
    assert_eq!(fixture.calls(), Vec::new());
    Ok(())
}

/// The HTTP failure shapes: an unknown project is 404, a branch conflict 409, any other
/// create failure 400, each with `{error_code, message}` and no Git or row change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_failure_statuses() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let before = fixture.snapshot().await?;
    let body = |project: Uuid, branch: &str, base: Option<&str>| {
        let mut body = json!({"project_id": project.to_string(), "branch_name": branch, "workspace_role": "client"});
        if let Some(base) = base {
            body["base_branch"] = json!(base);
        }
        body
    };
    let cases = [
        (
            body(Uuid::new_v4(), "seat", None),
            404,
            json!({"detail": "Project not found"}),
        ),
        (
            body(PROJECT, "existing-worktree", Some("main")),
            409,
            json!({"detail": {
                "error_code": "branch_conflict",
                "message": "Worktree already exists for branch 'existing-worktree'",
            }}),
        ),
        (
            body(PROJECT, "seat", Some("missing-base")),
            400,
            json!({"detail": {
                "error_code": "base_ref_unavailable",
                "message": "Cannot resolve selected base refs/heads/missing-base",
            }}),
        ),
    ];
    for (request, status, detail) in cases {
        let answer = fixture.http(api_key(), &request).await?;
        assert_eq!(
            answer,
            json!({"claimed": true, "status": status, "body": detail}),
            "{request}"
        );
    }
    assert_eq!(fixture.snapshot().await?, before);
    assert_eq!(fixture.calls(), Vec::new());
    let checkout = fixture.default_path("seat");
    assert!(
        !checkout.exists(),
        "{}",
        checkout.to_str().context("seat path")?
    );
    Ok(())
}
