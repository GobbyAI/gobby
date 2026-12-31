//! The dormant commit-link tools against the recorded Python cases.
//!
//! Each case runs in a checkout built from the corpus's own fixed Git history, so a recorded SHA
//! is the SHA the tool reads. One recorded case is deliberately answered otherwise: Python's
//! `auto_link_commits` checks no claim and no lane, and the native tool does (COORD-25972-N2,
//! from tasks-family D10 and Q13b).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::ensure;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_tasks::mcp::commit_link_candidate_fragments;
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use serde_json::json;
use tower_service::Service;

use super::*;

const NAMES: [&str; 3] = ["link_commit", "unlink_commit", "auto_link_commits"];
const CALLER: &str = "40000000-0000-4000-8000-000000000001";
const CANDIDATE: &str = "427e27558468e475b080b5455c10a46e38c1733b";
pub(super) const UNREACHABLE: &str = "postgresql://test@127.0.0.1:1/test";

macro_rules! recorded {
    ($name:literal, $project:literal) => {
        Case {
            name: $name,
            project: $project,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: include_str!(concat!(
                "../../../../tests/contracts/v3/seeds/",
                $name,
                ".sql"
            )),
        }
    };
}

fn link_ok() -> Case {
    recorded!(
        "tasks_mcp_link_commit_ok",
        "0e955523-9a36-5022-a0fa-f9a41a6d2bcd"
    )
}

fn auto_link_ok() -> Case {
    recorded!(
        "tasks_mcp_auto_link_commits_ok",
        "c6ebd04d-84e0-568f-a98d-9b2b5da72b15"
    )
}

/// A checkout holding one of the corpus's fixed histories, left on its trunk.
pub(super) struct Checkout(pub(super) PathBuf);

impl Checkout {
    /// A repository with no commit yet.
    fn empty() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-links-mcp-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let mut checkout = Self(root);
        checkout.0 = checkout.0.canonicalize()?;
        checkout.git(&["init", "-q", "-b", "trunk"], 0)?;
        // The scan stores the abbreviation Git prints, which the recorder fixed at 12.
        checkout.git(&["config", "core.abbrev", "12"], 0)?;
        Ok(checkout)
    }

    /// `tests/contracts/recorder_v3_git.py::build_history`.
    pub(super) fn build(history: &str) -> Result<Self> {
        let checkout = Self::empty()?;
        let manifest = parsed(include_str!("../../../../tests/contracts/v3/manifest.json"));
        let history = &manifest["startup"]["tasks_mcp"]["git_histories"][history];
        let mut built = Vec::new();
        let commits = history["commits"].as_array().expect("commits");
        for (commit, second) in commits.iter().zip(1..) {
            let branch = commit["branch"].as_str().expect("branch");
            if branch != "trunk" {
                checkout.git(&["checkout", "-q", "-b", branch], second)?;
            }
            for (path, text) in commit["files"].as_object().expect("files") {
                let target = checkout.0.join(path);
                fs::create_dir_all(target.parent().expect("parent"))?;
                fs::write(target, text.as_str().expect("text"))?;
                checkout.git(&["add", "--", path], second)?;
            }
            let message = commit["message"].as_str().expect("message");
            checkout.git(&["commit", "-q", "-m", message], second)?;
            built.push(checkout.git(&["rev-parse", "HEAD"], second)?);
        }
        assert_eq!(Value::from(built), history["expected_shas"]);
        checkout.git(&["checkout", "-q", "trunk"], 0)?;
        Ok(checkout)
    }

    fn git(&self, args: &[&str], second: u32) -> Result<String> {
        let date = format!("2026-01-01T00:00:{second:02}Z");
        let output = Command::new("/usr/bin/git")
            .current_dir(&self.0)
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

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn candidate(url: &str) -> Result<ToolRegistry> {
    Ok(registry(commit_link_candidate_fragments(
        pool(url)?,
        MACHINE.to_owned(),
    ))?)
}

/// The case's project on its checkout, with the recorded caller session, then its SQL seed.
async fn seed(client: &Client, case: &Case, checkout: &Path) -> Result<ToolContext> {
    seed_machine(client).await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&case.project, &case.name],
        )
        .await?;
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&MACHINE, &case.project, &checkout.to_str().expect("UTF-8")],
        )
        .await?;
    let recorded = parsed(case.json);
    let label = recorded["credential"]
        .as_str()
        .and_then(|credential| credential.strip_prefix("session:"))
        .expect("a session credential");
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'claude', $4::text::uuid, 'active', 1)",
            &[
                &CALLER,
                &format!("{}/{label}", case.name),
                &MACHINE,
                &case.project,
            ],
        )
        .await?;
    client.batch_execute(case.sql).await?;
    Ok(ToolContext {
        session_id: Some(CALLER.to_owned()),
        project_id: Some(case.project.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: CALLER.to_owned(),
            project_id: case.project.to_owned(),
            user_id: None,
        }),
        ..ToolContext::default()
    })
}

/// Task #1's commit links, `None` when it has none.
async fn links(client: &Client, case: &Case) -> Result<Option<Value>> {
    Ok(client
        .query_opt(
            "SELECT commits::text FROM tasks WHERE project_id = $1::text::uuid AND seq_num = 1",
            &[&case.project],
        )
        .await?
        .and_then(|row| row.get::<_, Option<String>>(0))
        .map(|links| parsed(&links)))
}

/// The project's lifecycle audit as `[from, to, reason, actor]`.
async fn audit(client: &Client, case: &Case) -> Result<Vec<[String; 4]>> {
    Ok(client
        .query(
            "SELECT event.from_state, event.to_state, event.reason, event.by_actor::text
             FROM task_lifecycle_events event JOIN tasks task ON task.id = event.task_id
             WHERE task.project_id = $1::text::uuid",
            &[&case.project],
        )
        .await?
        .iter()
        .map(|row| [row.get(0), row.get(1), row.get(2), row.get(3)])
        .collect())
}

/// Replay one recorded case on its own database and check the stored links and audit.
fn replay_case(
    case: &Case,
    history: &str,
    check_stored: impl FnOnce(Option<Value>),
    audited: &[[&str; 4]],
) -> Result<()> {
    with_database_url(async |url, client| {
        let checkout = Checkout::build(history)?;
        let context = seed(&client, case, &checkout.0).await?;
        call(&candidate(&url)?, case, context).await?;
        check_stored(links(&client, case).await?);
        assert_eq!(audit(&client, case).await?, audited);
        Ok(())
    })
}

async fn answer(
    registry: &ToolRegistry,
    tool: &str,
    context: &ToolContext,
    arguments: Value,
) -> Result<Value> {
    Ok(registry
        .call(TASKS, tool, context.clone(), arguments)
        .await?)
}

#[test]
fn commit_link_descriptors_are_dormant_and_match_python() -> Result<()> {
    let pool = pool(UNREACHABLE)?;
    let mut production = read_fragments(Arc::clone(&pool));
    production.extend(write_fragments(Arc::clone(&pool)));
    let active = registry(production)?;
    // Inside a slot, contribution order is listing order: Python lists these before
    // get_task_diff.
    let mut fragments = commit_link_candidate_fragments(Arc::clone(&pool), MACHINE.to_owned());
    fragments.extend(read_fragments(pool));
    let composed = registry(fragments)?;
    let slot: Vec<&str> = names(&composed, TASKS)
        .into_iter()
        .filter(|name| NAMES.contains(name) || *name == "get_task_diff")
        .collect();
    assert_eq!(
        slot,
        [
            "link_commit",
            "unlink_commit",
            "auto_link_commits",
            "get_task_diff"
        ]
    );
    let listing = recorded_listing(TASKS);
    for (name, recording) in NAMES.into_iter().zip([
        include_str!("../../../../tests/contracts/v3/tasks_mcp_schema_link_commit.json"),
        include_str!("../../../../tests/contracts/v3/tasks_mcp_schema_unlink_commit.json"),
        include_str!("../../../../tests/contracts/v3/tasks_mcp_schema_auto_link_commits.json"),
    ]) {
        assert!(active.tool(TASKS, name).is_none(), "{name} is dormant");
        let definition = composed.tool(TASKS, name).expect(name);
        let expected = &structured(recording)["tool"];
        assert_eq!(definition.description(), expected["description"]);
        assert_eq!(definition.input_schema(), &expected["inputSchema"]);
        assert!(!definition.read_only());
        let listed = listing
            .iter()
            .find(|entry| entry["name"] == name)
            .expect(name);
        assert_eq!(
            definition.brief().map(Value::from),
            Some(listed["brief"].clone())
        );
    }
    Ok(())
}

#[test]
fn link_commit_matches_recorded_link() -> Result<()> {
    replay_case(
        &link_ok(),
        "candidate",
        |stored| assert_eq!(stored, Some(json!(["427e27558468"]))),
        &[],
    )
}

#[test]
fn link_commit_matches_recorded_closed_task() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_link_commit_closed_task",
        "359bf0c9-42fe-5f6c-ab11-ba5584918ed5"
    );
    replay_case(
        &case,
        "candidate",
        |stored| assert_eq!(stored, Some(json!(["427e27558468"]))),
        &[],
    )
}

#[test]
fn link_commit_matches_recorded_invalid_sha() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_link_commit_invalid_sha",
        "e4ea8811-c462-5c22-9bb7-516f33945d92"
    );
    replay_case(&case, "candidate", |stored| assert_eq!(stored, None), &[])
}

#[test]
fn link_commit_matches_recorded_foreign_claim_refusal() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_link_commit_claim_authority_required",
        "87894430-7053-5655-8cb8-81e4ede78829"
    );
    replay_case(&case, "candidate", |stored| assert_eq!(stored, None), &[])
}

#[test]
fn unlink_commit_matches_recorded_unlink_and_audit() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_unlink_commit_ok",
        "164dfaaf-d7da-5e70-8831-a5677bfad414"
    );
    replay_case(
        &case,
        "candidate",
        |stored| assert_eq!(stored, None),
        &[[
            "commit:linked",
            "commit:unlinked",
            "Unlinked 427e27558468: Synthetic commit belongs to another task",
            CALLER,
        ]],
    )
}

#[test]
fn unlink_commit_matches_recorded_integration_branch_refusal() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_unlink_commit_integration_branch_refusal",
        "89a0fe9b-0b92-5ca6-84ea-94a8a6b9cb7c"
    );
    replay_case(
        &case,
        "candidate",
        |stored| assert_eq!(stored, Some(json!(["370f771a3f7a"]))),
        &[],
    )
}

#[test]
fn unlink_commit_matches_recorded_foreign_claim_refusal() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_unlink_commit_claim_authority_required",
        "e057a916-8092-5414-b12a-b9bd6ec69b9a"
    );
    replay_case(
        &case,
        "candidate",
        |stored| assert_eq!(stored, Some(json!(["427e27558468"]))),
        &[],
    )
}

#[test]
fn auto_link_commits_matches_recorded_link() -> Result<()> {
    replay_case(
        &auto_link_ok(),
        "autolink",
        |stored| assert_eq!(stored, Some(json!(["7457a78350ca"]))),
        &[],
    )
}

#[test]
fn auto_link_commits_matches_recorded_not_found() -> Result<()> {
    let case = Case {
        name: "tasks_mcp_auto_link_commits_not_found",
        project: "0e80238f-ba9d-5f28-9310-d40166075f08",
        json: include_str!(
            "../../../../tests/contracts/v3/tasks_mcp_auto_link_commits_not_found.json"
        ),
        sql: "",
    };
    replay_case(&case, "candidate", |stored| assert_eq!(stored, None), &[])
}

/// D10: Python links the recorded case's foreign-claimed task; the native tool refuses it with
/// the envelope its sibling link tools answer.
#[test]
fn auto_link_commits_refuses_a_foreign_claim_python_links() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_auto_link_commits_without_claim_authority",
        "1fff3b04-a183-50af-a74e-ef2310411cb8"
    );
    with_database_url(async |url, client| {
        let checkout = Checkout::build("autolink")?;
        let context = seed(&client, &case, &checkout.0).await?;
        let arguments = parsed(case.json)["invocation"]["arguments"].clone();
        let refused = answer(&candidate(&url)?, "auto_link_commits", &context, arguments).await?;
        assert_eq!(
            refused,
            json!({
                "success": false,
                "status": "error",
                "error": "Cannot auto_link_commits: task #1 is claimed by session \
                          '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa21'.",
                "error_code": "TASK_CLAIM_CONFLICT",
                "claimed_by": "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa21",
                "message": "Message the owner via gobby-agents:send_message; claim_task if the \
                            claim is stale.",
            })
        );
        assert_eq!(links(&client, &case).await?, None);
        Ok(())
    })
}

/// `can_manage_task_claims` (`_authorization.py`): a root session whose installed definition
/// manages claims changes the links of a task another session claims; a spawned one does not.
#[test]
fn a_root_claim_manager_changes_the_links_of_a_foreign_claim() -> Result<()> {
    let cases = [
        (
            recorded!(
                "tasks_mcp_link_commit_claim_authority_required",
                "87894430-7053-5655-8cb8-81e4ede78829"
            ),
            "candidate",
            None,
            Some(json!(["427e27558468"])),
        ),
        (
            recorded!(
                "tasks_mcp_unlink_commit_claim_authority_required",
                "e057a916-8092-5414-b12a-b9bd6ec69b9a"
            ),
            "candidate",
            Some(json!(["427e27558468"])),
            None,
        ),
        (
            recorded!(
                "tasks_mcp_auto_link_commits_without_claim_authority",
                "1fff3b04-a183-50af-a74e-ef2310411cb8"
            ),
            "autolink",
            None,
            Some(json!(["a079413dfde2"])),
        ),
    ];
    for (case, history, before, after) in cases {
        with_database_url(async |url, client| {
            let checkout = Checkout::build(history)?;
            let context = seed(&client, &case, &checkout.0).await?;
            seed_claim_manager(&client, &case).await?;
            let registry = candidate(&url)?;
            let invocation = parsed(case.json)["invocation"].clone();
            let tool = invocation["tool"].as_str().expect("a tool");
            for (depth, code, stored) in [
                (1, json!("TASK_CLAIM_CONFLICT"), &before),
                (0, Value::Null, &after),
            ] {
                client
                    .execute(
                        "UPDATE sessions SET agent_depth = $2 WHERE id = $1::text::uuid",
                        &[&CALLER, &depth],
                    )
                    .await?;
                let answered =
                    answer(&registry, tool, &context, invocation["arguments"].clone()).await?;
                assert_eq!(answered["error_code"], code, "{tool} {depth}: {answered}");
                assert_eq!(&links(&client, &case).await?, stored, "{tool} {depth}");
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// The caller's role on an installed definition that holds every permission.
async fn seed_claim_manager(client: &Client, case: &Case) -> Result<()> {
    let definition = json!({
        "name": "claim-manager-fixture",
        "capabilities": ["*"],
        "prompts": {"agent": "claim manager fixture"},
        "workflows": {"rule_selectors": {}},
    });
    ensure!(
        AgentDefinitionBody::validate(definition.clone(), InputMode::IgnoreExtras).is_ok(),
        "the seeded definition validates"
    );
    client
        .execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
             VALUES (gen_random_uuid(), $1::text::uuid, 'claim-manager-fixture', $2, true)",
            &[&case.project, &definition],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, '{\"_agent_type\":\"claim-manager-fixture\"}')",
            &[&CALLER],
        )
        .await?;
    Ok(())
}

/// D10 and Q13b: a scan that names no task is the coordinator lane's. An empty reference names
/// no task, as in Python, and the operator's keyed call carries no session.
#[test]
fn auto_link_commits_keeps_the_project_scan_to_the_operator() -> Result<()> {
    let case = auto_link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("autolink")?;
        let session = seed(&client, &case, &checkout.0).await?;
        let registry = candidate(&url)?;
        for arguments in [json!({}), json!({"task_id": ""})] {
            let refused = answer(&registry, "auto_link_commits", &session, arguments).await?;
            assert_eq!(
                refused,
                json!({
                    "error": "Cannot auto_link_commits: a project-wide scan is coordinator-lane \
                              only, and no verified coordinator capability is available."
                })
            );
        }
        assert_eq!(links(&client, &case).await?, None);
        let operator = ToolContext {
            session_id: None,
            caller: Some(ToolCaller::ApiKey {
                user_id: "operator".to_owned(),
            }),
            ..session
        };
        let linked = answer(&registry, "auto_link_commits", &operator, json!({})).await?;
        assert_eq!(
            linked,
            json!({
                "linked_tasks": {"#1": ["7457a78350ca"]},
                "total_linked": 1,
                "skipped": 0,
                "skipped_refs": {},
            })
        );
        assert_eq!(links(&client, &case).await?, Some(json!(["7457a78350ca"])));
        Ok(())
    })
}

async fn operator_commit_request(
    url: &str,
    project: &str,
    verb: &str,
    admission: Admission,
    body: String,
) -> Result<(StatusCode, String)> {
    let mut router = gobby_tasks::operator_list::router::<()>(pool(url)?, MACHINE);
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/operator/tasks/commit/{verb}"))
        .header("x-gobby-project-id", project)
        .extension(admission)
        .body(Body::from(body))?;
    std::future::poll_fn(|cx| Service::<Request<Body>>::poll_ready(&mut router, cx)).await?;
    let response = router.call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok((status, String::from_utf8(bytes.to_vec())?))
}

fn operator_commit_api_key(machine_id: &str) -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: "fixture-user".into(),
        machine_id: machine_id.into(),
        key_id: "fixture-key".into(),
    })
}

#[test]
fn operator_commit_auto_break_glass_scans_claimed_tasks_in_the_selected_project() -> Result<()> {
    let case = auto_link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("autolink")?;
        seed(&client, &case, &checkout.0).await?;
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $1::text::uuid
                 WHERE project_id = $2::text::uuid AND seq_num = 1",
                &[&CALLER, &case.project],
            )
            .await?;
        let (status, body) = operator_commit_request(
            &url,
            case.project,
            "auto",
            Admission::Admitted(Caller::BreakGlass),
            "{}".into(),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let body: Value = serde_json::from_str(&body)?;
        assert_eq!(body["total_linked"], 1);
        assert_eq!(body["linked_tasks"], json!({"#1": ["7457a78350ca"]}));
        assert_eq!(links(&client, &case).await?, Some(json!(["7457a78350ca"])));
        Ok(())
    })
}

#[test]
fn operator_commit_unlink_audits_operator_and_reason_on_claimed_task() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_unlink_commit_claim_authority_required",
        "e057a916-8092-5414-b12a-b9bd6ec69b9a"
    );
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        seed(&client, &case, &checkout.0).await?;
        let task = task_id(&client, &case).await?;
        let (status, body) = operator_commit_request(
            &url,
            case.project,
            "unlink",
            operator_commit_api_key(MACHINE),
            json!({"task_id": task, "commit_sha": CANDIDATE, "reason": "Moved"}).to_string(),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let body: Value = serde_json::from_str(&body)?;
        assert_eq!(body["commits"], json!([]));
        assert_eq!(links(&client, &case).await?, None);
        assert_eq!(
            audit(&client, &case).await?,
            [[
                "commit:linked",
                "commit:unlinked",
                "Unlinked 427e27558468: Moved",
                "operator"
            ]]
        );
        Ok(())
    })
}

#[test]
fn operator_commit_link_updates_a_claimed_task() -> Result<()> {
    let case = link_claimed();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        seed(&client, &case, &checkout.0).await?;
        let task = task_id(&client, &case).await?;
        let (status, body) = operator_commit_request(
            &url,
            case.project,
            "link",
            operator_commit_api_key(MACHINE),
            json!({"task_id": task, "commit_sha": CANDIDATE}).to_string(),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(links(&client, &case).await?, Some(json!(["427e27558468"])));
        Ok(())
    })
}

#[test]
fn operator_commit_link_refuses_a_key_from_another_machine_before_git() -> Result<()> {
    let case = link_claimed();
    with_database_url(async |url, client| {
        let checkout = Checkout::empty()?;
        seed(&client, &case, &checkout.0).await?;
        let task = task_id(&client, &case).await?;
        let (status, body) = operator_commit_request(
            &url,
            case.project,
            "link",
            operator_commit_api_key(AWAY_MACHINE),
            json!({"task_id": task, "commit_sha": CANDIDATE}).to_string(),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("MACHINE_MISMATCH"), "{body}");
        assert_eq!(links(&client, &case).await?, None);
        assert!(audit(&client, &case).await?.is_empty());
        Ok(())
    })
}

#[tokio::test]
async fn operator_commit_routes_refuse_browser_and_agent_before_decoding_or_querying() -> Result<()> {
    for verb in ["auto", "link", "unlink"] {
        for caller in [
            Caller::Browser {
                user_id: "fixture-user".into(),
            },
            Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: CALLER.into(),
                project_id: link_claimed().project.into(),
                machine_id: MACHINE.into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 1_700_000_000,
                exp: 1_700_003_600,
            }),
        ] {
            let (status, body) = operator_commit_request(
                UNREACHABLE,
                "invalid-project",
                verb,
                Admission::Admitted(caller),
                "not JSON".into(),
            )
            .await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "{verb}: {body}");
            assert!(body.contains("route_not_permitted"), "{verb}: {body}");
        }
    }
    Ok(())
}

fn outside_refusal() -> Value {
    json!({
        "error": "project_path is outside the task project repo and registered task/ancestor \
                  worktree or clone paths"
    })
}

#[test]
fn auto_link_commits_passes_since_and_project_path_to_the_scan() -> Result<()> {
    let case = auto_link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("autolink")?;
        let outside = Checkout::build("base")?;
        let context = seed(&client, &case, &checkout.0).await?;
        let registry = candidate(&url)?;
        let later = json!({"task_id": "#1", "since": "2026-01-02T00:00:00Z"});
        assert_eq!(
            answer(&registry, "auto_link_commits", &context, later).await?,
            json!({"linked_tasks": {}, "total_linked": 0, "skipped": 0, "skipped_refs": {}})
        );
        let elsewhere = json!({"task_id": "#1", "project_path": outside.0});
        assert_eq!(
            answer(&registry, "auto_link_commits", &context, elsewhere).await?,
            outside_refusal()
        );
        assert_eq!(links(&client, &case).await?, None);
        // Python reads an empty path and an empty since as absent.
        let empty = json!({"task_id": "#1", "since": "", "project_path": ""});
        let linked = answer(&registry, "auto_link_commits", &context, empty).await?;
        assert_eq!(linked["linked_tasks"], json!({"#1": ["7457a78350ca"]}));
        Ok(())
    })
}

#[test]
fn link_and_unlink_pass_the_candidate_flag_and_project_path() -> Result<()> {
    let case = link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        let outside = Checkout::build("base")?;
        let context = seed(&client, &case, &checkout.0).await?;
        let registry = candidate(&url)?;
        for name in ["link_commit", "unlink_commit"] {
            let mut elsewhere = arguments(name);
            elsewhere["project_path"] = json!(outside.0);
            assert_eq!(
                answer(&registry, name, &context, elsewhere).await?,
                outside_refusal(),
                "{name}"
            );
        }
        assert_eq!(links(&client, &case).await?, None);
        let mut declared = arguments("link_commit");
        declared["candidate"] = json!(true);
        declared["project_path"] = json!(checkout.0);
        let linked = answer(&registry, "link_commit", &context, declared).await?;
        assert_eq!(linked["declared_candidate"], "427e27558468");
        assert_eq!(linked["commits"], json!(["427e27558468"]));
        Ok(())
    })
}

/// Arguments that satisfy each tool's schema.
fn arguments(tool: &str) -> Value {
    match tool {
        "link_commit" => json!({"task_id": "#1", "commit_sha": CANDIDATE}),
        "unlink_commit" => json!({"task_id": "#1", "commit_sha": CANDIDATE, "reason": "moved"}),
        _ => json!({"task_id": "#1"}),
    }
}

const LINK_OWNED_BY: &str = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b7f01";
const AWAY_MACHINE: &str = "30000000-0000-4000-8000-0000000000a2";
const AWAY_SESSION: &str = "40000000-0000-4000-8000-0000000000a2";
const OTHER_PROJECT: &str = "50000000-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "40000000-0000-4000-8000-0000000000b1";

/// Task #1 is claimed by [`LINK_OWNED_BY`] and links no commit.
fn link_claimed() -> Case {
    recorded!(
        "tasks_mcp_link_commit_claim_authority_required",
        "87894430-7053-5655-8cb8-81e4ede78829"
    )
}

fn api_key() -> ToolCaller {
    ToolCaller::ApiKey {
        user_id: "operator".to_owned(),
    }
}

fn browser() -> ToolCaller {
    ToolCaller::Browser {
        user_id: "operator".to_owned(),
    }
}

/// An operator's call that names no session.
fn operator(context: &ToolContext) -> ToolContext {
    ToolContext {
        session_id: None,
        caller: Some(api_key()),
        ..context.clone()
    }
}

/// A call with no verified caller. The session it names proves nothing, so it has no standing.
fn anonymous(context: &ToolContext) -> ToolContext {
    ToolContext {
        caller: None,
        ..context.clone()
    }
}

/// Python's claim refusal for a call without session context: no `message` key.
fn session_required(tool: &str, owner: &str) -> Value {
    json!({
        "success": false,
        "status": "error",
        "error": format!(
            "Cannot {tool}: task #1 is claimed by session '{owner}' and no session context is \
             available."
        ),
        "error_code": "SESSION_REQUIRED",
        "claimed_by": owner,
    })
}

fn coordinator_only() -> Value {
    json!({
        "error": "Cannot auto_link_commits: a project-wide scan is coordinator-lane only, and no \
                  verified coordinator capability is available."
    })
}

/// The answer that links the autolink history's one commit for `#1`.
fn auto_linked() -> Value {
    json!({
        "linked_tasks": {"#1": ["7457a78350ca"]},
        "total_linked": 1,
        "skipped": 0,
        "skipped_refs": {},
    })
}

async fn task_id(client: &Client, case: &Case) -> Result<String> {
    Ok(client
        .query_one(
            "SELECT id::text FROM tasks WHERE project_id = $1::text::uuid AND seq_num = 1",
            &[&case.project],
        )
        .await?
        .get(0))
}

/// Enroll a second machine under the first one's owner.
async fn enroll_away_machine(client: &Client) -> Result<()> {
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id)
             SELECT $1::text::uuid, 'away', owner_user_id FROM machines
             WHERE id = $2::text::uuid",
            &[&AWAY_MACHINE, &MACHINE],
        )
        .await?;
    Ok(())
}

async fn register_checkout(
    client: &Client,
    machine: &str,
    project: &str,
    checkout: &Path,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&machine, &project, &checkout.to_str().expect("UTF-8")],
        )
        .await?;
    Ok(())
}

/// Register a second project with a checkout and a session on this machine; returns that
/// session's context.
async fn seed_other_project(
    client: &Client,
    name: &str,
    checkout: &Path,
    context: &ToolContext,
) -> Result<ToolContext> {
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&OTHER_PROJECT, &name],
        )
        .await?;
    register_checkout(client, MACHINE, OTHER_PROJECT, checkout).await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ($1::text::uuid, 'other', $2::text::uuid, 'claude', $3::text::uuid, 'active', 1)",
            &[&OTHER_SESSION, &MACHINE, &OTHER_PROJECT],
        )
        .await?;
    Ok(ToolContext {
        session_id: Some(OTHER_SESSION.to_owned()),
        project_id: Some(OTHER_PROJECT.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: OTHER_SESSION.to_owned(),
            project_id: OTHER_PROJECT.to_owned(),
            user_id: None,
        }),
        ..context.clone()
    })
}

async fn rename_project(client: &Client, project: &str, name: &str) -> Result<()> {
    client
        .execute(
            "UPDATE projects SET name = $2 WHERE id = $1::text::uuid",
            &[&project, &name],
        )
        .await?;
    Ok(())
}

/// Python's `require_claim_authority` answers `SESSION_REQUIRED` to any caller without a session,
/// the operator included.
#[test]
fn link_commit_without_a_session_is_refused_on_a_claimed_task() -> Result<()> {
    let case = link_claimed();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        let context = seed(&client, &case, &checkout.0).await?;
        let registry = candidate(&url)?;
        for context in [operator(&context), anonymous(&context)] {
            assert_eq!(
                answer(&registry, "link_commit", &context, arguments("link_commit")).await?,
                session_required("link_commit", LINK_OWNED_BY),
                "{:?}",
                context.caller
            );
            assert_eq!(links(&client, &case).await?, None);
        }
        Ok(())
    })
}

#[test]
fn link_commit_without_a_verified_caller_links_an_unclaimed_task() -> Result<()> {
    let case = link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        let context = anonymous(&seed(&client, &case, &checkout.0).await?);
        let registry = candidate(&url)?;
        let linked = answer(&registry, "link_commit", &context, arguments("link_commit")).await?;
        assert_eq!(linked["commits"], json!(["427e27558468"]), "{linked}");
        assert_eq!(links(&client, &case).await?, Some(json!(["427e27558468"])));
        Ok(())
    })
}

/// Python takes the project from the task a UUID names, so an operator's call needs none of its
/// own. The claim refusal stays.
#[test]
fn an_operator_without_a_project_links_an_unclaimed_task_by_uuid() -> Result<()> {
    for (tool, case, checkout, commit) in [
        ("link_commit", link_ok(), "candidate", "427e27558468"),
        (
            "auto_link_commits",
            auto_link_ok(),
            "autolink",
            "7457a78350ca",
        ),
    ] {
        with_database_url(async |url, client| {
            let checkout = Checkout::build(checkout)?;
            let context = ToolContext {
                project_id: None,
                ..operator(&seed(&client, &case, &checkout.0).await?)
            };
            let registry = candidate(&url)?;
            let mut named = arguments(tool);
            named["task_id"] = json!(task_id(&client, &case).await?);
            let linked = answer(&registry, tool, &context, named).await?;
            assert!(linked.get("error").is_none(), "{tool}: {linked}");
            assert_eq!(
                links(&client, &case).await?,
                Some(json!([commit])),
                "{tool}"
            );
            Ok(())
        })?;
    }
    let case = link_claimed();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        let context = ToolContext {
            project_id: None,
            ..operator(&seed(&client, &case, &checkout.0).await?)
        };
        let registry = candidate(&url)?;
        let mut named = arguments("link_commit");
        named["task_id"] = json!(task_id(&client, &case).await?);
        let refused = answer(&registry, "link_commit", &context, named).await?;
        assert_eq!(refused["error_code"], "SESSION_REQUIRED", "{refused}");
        assert_eq!(links(&client, &case).await?, None);
        Ok(())
    })
}

/// The project-wide scan stays refused without a verified caller (COORD-25972-N2).
#[test]
fn auto_link_commits_without_a_verified_caller_takes_only_a_named_task() -> Result<()> {
    let case = auto_link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("autolink")?;
        let context = anonymous(&seed(&client, &case, &checkout.0).await?);
        let registry = candidate(&url)?;
        assert_eq!(
            answer(&registry, "auto_link_commits", &context, json!({})).await?,
            coordinator_only()
        );
        assert_eq!(links(&client, &case).await?, None);
        let named = arguments("auto_link_commits");
        assert_eq!(
            answer(&registry, "auto_link_commits", &context, named).await?,
            auto_linked()
        );
        assert_eq!(links(&client, &case).await?, Some(json!(["7457a78350ca"])));
        Ok(())
    })
}

/// Auto-link on a claimed task: refused without a verified caller (tasks-family 2.1 and D10),
/// allowed for the operator, as in Python.
#[test]
fn auto_link_commits_on_a_claimed_task_needs_a_verified_caller() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_auto_link_commits_without_claim_authority",
        "1fff3b04-a183-50af-a74e-ef2310411cb8"
    );
    with_database_url(async |url, client| {
        let checkout = Checkout::build("autolink")?;
        let context = seed(&client, &case, &checkout.0).await?;
        let registry = candidate(&url)?;
        let named = arguments("auto_link_commits");
        let unverified = anonymous(&context);
        assert_eq!(
            answer(&registry, "auto_link_commits", &unverified, named.clone()).await?,
            session_required("auto_link_commits", "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bfa21")
        );
        assert_eq!(links(&client, &case).await?, None);
        let linked = answer(&registry, "auto_link_commits", &operator(&context), named).await?;
        assert_eq!(linked["linked_tasks"], json!({"#1": ["a079413dfde2"]}));
        Ok(())
    })
}

/// Python checks for a session before the claim, so a claimed task gets the same flat answer.
#[test]
fn unlink_commit_without_a_session_changes_nothing() -> Result<()> {
    for case in [
        recorded!(
            "tasks_mcp_unlink_commit_ok",
            "164dfaaf-d7da-5e70-8831-a5677bfad414"
        ),
        recorded!(
            "tasks_mcp_unlink_commit_claim_authority_required",
            "e057a916-8092-5414-b12a-b9bd6ec69b9a"
        ),
    ] {
        with_database_url(async |url, client| {
            let checkout = Checkout::build("candidate")?;
            let context = seed(&client, &case, &checkout.0).await?;
            let registry = candidate(&url)?;
            for context in [operator(&context), anonymous(&context)] {
                let request = arguments("unlink_commit");
                assert_eq!(
                    answer(&registry, "unlink_commit", &context, request).await?,
                    json!({"error": "Unlinking a commit requires session context."}),
                    "{} {:?}",
                    case.name,
                    context.caller
                );
            }
            assert_eq!(links(&client, &case).await?, Some(json!(["427e27558468"])));
            assert!(audit(&client, &case).await?.is_empty());
            Ok(())
        })?;
    }
    Ok(())
}

/// Python lets an operator act as a session it names (`_speaks_for_caller`), with that session's
/// standing and no more.
#[test]
fn a_key_or_browser_call_has_the_standing_of_the_session_it_names() -> Result<()> {
    let case = link_claimed();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        let context = seed(&client, &case, &checkout.0).await?;
        let registry = candidate(&url)?;
        let naming = |caller: ToolCaller, session: &str| ToolContext {
            session_id: Some(session.to_owned()),
            caller: Some(caller),
            ..context.clone()
        };
        let unknown = "40000000-0000-4000-8000-0000000000ff";
        for caller in [api_key(), browser()] {
            for name in NAMES {
                let other = naming(caller.clone(), CALLER);
                assert_eq!(
                    answer(&registry, name, &other, arguments(name)).await?,
                    json!({
                        "success": false,
                        "status": "error",
                        "error": format!(
                            "Cannot {name}: task #1 is claimed by session '{LINK_OWNED_BY}'."
                        ),
                        "error_code": "TASK_CLAIM_CONFLICT",
                        "claimed_by": LINK_OWNED_BY,
                        "message": "Message the owner via gobby-agents:send_message; claim_task \
                                    if the claim is stale.",
                    })
                );
                let nobody = naming(caller.clone(), unknown);
                assert_eq!(
                    answer(&registry, name, &nobody, arguments(name)).await?,
                    json!({"error": format!("Session {unknown} not found.")})
                );
            }
            let owner = naming(caller, LINK_OWNED_BY);
            assert_eq!(
                answer(&registry, "auto_link_commits", &owner, json!({})).await?,
                coordinator_only()
            );
        }
        assert_eq!(links(&client, &case).await?, None);
        let owner = naming(api_key(), LINK_OWNED_BY);
        let linked = answer(&registry, "link_commit", &owner, arguments("link_commit")).await?;
        assert_eq!(linked["commits"], json!(["427e27558468"]), "{linked}");
        let owner = naming(browser(), LINK_OWNED_BY);
        let unlinked = answer(
            &registry,
            "unlink_commit",
            &owner,
            arguments("unlink_commit"),
        )
        .await?;
        assert_eq!(unlinked["unlinked"], "427e27558468", "{unlinked}");
        assert_eq!(links(&client, &case).await?, None);
        assert_eq!(
            audit(&client, &case).await?,
            [[
                "commit:linked",
                "commit:unlinked",
                "Unlinked 427e27558468: moved",
                LINK_OWNED_BY,
            ]]
        );
        Ok(())
    })
}

/// Python's `MachineOwnershipMismatchError.to_dict()`, raised after the task is resolved.
#[test]
fn commit_link_tools_answer_another_machines_session_with_the_ownership_envelope() -> Result<()> {
    let case = link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        let context = seed(&client, &case, &checkout.0).await?;
        enroll_away_machine(&client).await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                       seq_num)
                 VALUES ($1::text::uuid, 'away', $2::text::uuid, 'claude', $3::text::uuid,
                         'active', 9)",
                &[&AWAY_SESSION, &AWAY_MACHINE, &case.project],
            )
            .await?;
        let away = ToolContext {
            session_id: Some(AWAY_SESSION.to_owned()),
            machine_id: Some(AWAY_MACHINE.to_owned()),
            caller: Some(ToolCaller::Session {
                session_id: AWAY_SESSION.to_owned(),
                project_id: case.project.to_owned(),
                user_id: None,
            }),
            ..context
        };
        let registry = candidate(&url)?;
        for name in NAMES {
            assert_eq!(
                answer(&registry, name, &away, arguments(name)).await?,
                json!({
                    "success": false,
                    "error": format!(
                        "Project_checkout {} belongs to machine {AWAY_MACHINE}, not current \
                         machine {MACHINE}",
                        case.project
                    ),
                    "error_code": "machine_ownership_mismatch",
                    "resource_kind": "project_checkout",
                    "resource_id": case.project,
                    "owner_machine_id": AWAY_MACHINE,
                    "current_machine_id": MACHINE,
                }),
                "{name}"
            );
            let mut missing = arguments(name);
            missing["task_id"] = json!("#9");
            let refused = answer(&registry, name, &away, missing).await?;
            let error = refused["error"].as_str().unwrap_or_default();
            assert!(error.starts_with("Invalid task_id: "), "{name}: {refused}");
        }
        assert_eq!(links(&client, &case).await?, None);
        Ok(())
    })
}

/// Python's scan raises when `git log` fails, so the call fails instead of answering.
#[test]
fn auto_link_commits_raises_when_the_history_cannot_be_read() -> Result<()> {
    let case = auto_link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::empty()?;
        let context = seed(&client, &case, &checkout.0).await?;
        let registry = candidate(&url)?;
        let named = arguments("auto_link_commits");
        let raised = answer(&registry, "auto_link_commits", &context, named)
            .await
            .expect_err("an unreadable history raises")
            .to_string();
        assert!(
            raised.contains(
                "git log unavailable: fatal: your current branch 'trunk' does not have any \
                 commits yet"
            ),
            "{raised}"
        );
        Ok(())
    })
}

/// A task UUID resolves in any project, and the task's own project selects the checkout.
#[test]
fn link_and_unlink_reach_a_task_of_another_project_by_uuid() -> Result<()> {
    let case = link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        let elsewhere = Checkout::build("base")?;
        let context = seed(&client, &case, &checkout.0).await?;
        let caller = seed_other_project(&client, "caller-side", &elsewhere.0, &context).await?;
        let task = task_id(&client, &case).await?;
        let registry = candidate(&url)?;
        let mut link = arguments("link_commit");
        link["task_id"] = json!(task);
        assert_eq!(
            answer(&registry, "link_commit", &caller, link).await?,
            json!({"task_id": task, "commits": ["427e27558468"], "declared_candidate": null})
        );
        assert_eq!(links(&client, &case).await?, Some(json!(["427e27558468"])));
        let mut unlink = arguments("unlink_commit");
        unlink["task_id"] = json!(task);
        assert_eq!(
            answer(&registry, "unlink_commit", &caller, unlink).await?,
            json!({"task_id": task, "commits": [], "unlinked": "427e27558468"})
        );
        assert_eq!(links(&client, &case).await?, None);
        Ok(())
    })
}

/// For another project's task, Python reads the task's checkout and resolves `#N` in the task's
/// project, but keeps only the tags that carry the caller's project name.
#[test]
fn auto_link_commits_reads_another_projects_task_under_the_callers_project_name() -> Result<()> {
    let case = auto_link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("autolink")?;
        let elsewhere = Checkout::build("base")?;
        let context = seed(&client, &case, &checkout.0).await?;
        let caller = seed_other_project(&client, "caller-side", &elsewhere.0, &context).await?;
        let named = json!({"task_id": task_id(&client, &case).await?});
        let registry = candidate(&url)?;
        assert_eq!(
            answer(&registry, "auto_link_commits", &caller, named.clone()).await?,
            json!({"linked_tasks": {}, "total_linked": 0, "skipped": 0, "skipped_refs": {}})
        );
        assert_eq!(links(&client, &case).await?, None);
        rename_project(&client, case.project, "task-side").await?;
        rename_project(&client, OTHER_PROJECT, case.name).await?;
        assert_eq!(
            answer(&registry, "auto_link_commits", &caller, named).await?,
            auto_linked()
        );
        assert_eq!(links(&client, &case).await?, Some(json!(["7457a78350ca"])));
        Ok(())
    })
}

/// Python's project scan accepts a path under any project root registered on this machine.
#[test]
fn the_operators_scan_accepts_another_registered_projects_checkout() -> Result<()> {
    let case = auto_link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("base")?;
        let other = Checkout::build("autolink")?;
        let away = Checkout::build("autolink")?;
        let context = seed(&client, &case, &checkout.0).await?;
        seed_other_project(&client, "other-side", &other.0, &context).await?;
        enroll_away_machine(&client).await?;
        register_checkout(&client, AWAY_MACHINE, OTHER_PROJECT, &away.0).await?;
        let operator = operator(&context);
        let registry = candidate(&url)?;
        // A root registered on another machine does not count here.
        let scan = json!({"project_path": away.0});
        assert_eq!(
            answer(&registry, "auto_link_commits", &operator, scan).await?,
            json!({"error": "project_path is not a registered project repository"})
        );
        assert_eq!(links(&client, &case).await?, None);
        let scan = json!({"project_path": other.0});
        assert_eq!(
            answer(&registry, "auto_link_commits", &operator, scan).await?,
            auto_linked()
        );
        assert_eq!(links(&client, &case).await?, Some(json!(["7457a78350ca"])));
        Ok(())
    })
}

#[test]
fn commit_link_tools_hide_a_storage_failure() -> Result<()> {
    let registry = candidate(UNREACHABLE)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            for name in NAMES {
                let failed = registry
                    .call(TASKS, name, ToolContext::default(), arguments(name))
                    .await
                    .expect_err(name)
                    .to_string();
                assert!(
                    failed.contains("Task storage is temporarily unavailable."),
                    "{name}: {failed}"
                );
                assert!(!failed.contains("127.0.0.1"), "{name}: {failed}");
            }
            Ok(())
        })
}
