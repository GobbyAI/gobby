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
use gobby_tasks::mcp::commit_link_candidate_fragments;
use serde_json::json;

use super::*;

const NAMES: [&str; 3] = ["link_commit", "unlink_commit", "auto_link_commits"];
const CALLER: &str = "40000000-0000-4000-8000-000000000001";
const CANDIDATE: &str = "427e27558468e475b080b5455c10a46e38c1733b";
const UNREACHABLE: &str = "postgresql://test@127.0.0.1:1/test";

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
struct Checkout(PathBuf);

impl Checkout {
    /// `tests/contracts/recorder_v3_git.py::build_history`.
    fn build(history: &str) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-links-mcp-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let mut checkout = Self(root);
        checkout.0 = checkout.0.canonicalize()?;
        checkout.git(&["init", "-q", "-b", "trunk"], 0)?;
        // The scan stores the abbreviation Git prints, which the recorder fixed at 12.
        checkout.git(&["config", "core.abbrev", "12"], 0)?;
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

/// Replay one recorded case on its own database; `stored` and `audited` are what it leaves.
fn replay_case(
    case: &Case,
    history: &str,
    stored: Option<Value>,
    audited: &[[&str; 4]],
) -> Result<()> {
    with_database_url(async |url, client| {
        let checkout = Checkout::build(history)?;
        let context = seed(&client, case, &checkout.0).await?;
        call(&candidate(&url)?, case, context).await?;
        assert_eq!(links(&client, case).await?, stored);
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
    replay_case(&link_ok(), "candidate", Some(json!(["427e27558468"])), &[])
}

#[test]
fn link_commit_matches_recorded_closed_task() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_link_commit_closed_task",
        "359bf0c9-42fe-5f6c-ab11-ba5584918ed5"
    );
    replay_case(&case, "candidate", Some(json!(["427e27558468"])), &[])
}

#[test]
fn link_commit_matches_recorded_invalid_sha() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_link_commit_invalid_sha",
        "e4ea8811-c462-5c22-9bb7-516f33945d92"
    );
    replay_case(&case, "candidate", None, &[])
}

#[test]
fn link_commit_matches_recorded_foreign_claim_refusal() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_link_commit_claim_authority_required",
        "87894430-7053-5655-8cb8-81e4ede78829"
    );
    replay_case(&case, "candidate", None, &[])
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
        None,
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
    replay_case(&case, "candidate", Some(json!(["370f771a3f7a"])), &[])
}

#[test]
fn unlink_commit_matches_recorded_foreign_claim_refusal() -> Result<()> {
    let case = recorded!(
        "tasks_mcp_unlink_commit_claim_authority_required",
        "e057a916-8092-5414-b12a-b9bd6ec69b9a"
    );
    replay_case(&case, "candidate", Some(json!(["427e27558468"])), &[])
}

#[test]
fn auto_link_commits_matches_recorded_link() -> Result<()> {
    replay_case(
        &auto_link_ok(),
        "autolink",
        Some(json!(["7457a78350ca"])),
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
    replay_case(&case, "candidate", None, &[])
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

#[test]
fn commit_link_tools_refuse_an_unverified_caller() -> Result<()> {
    let case = link_ok();
    with_database_url(async |url, client| {
        let checkout = Checkout::build("candidate")?;
        let context = ToolContext {
            caller: None,
            ..seed(&client, &case, &checkout.0).await?
        };
        let registry = candidate(&url)?;
        for name in NAMES {
            assert_eq!(
                answer(&registry, name, &context, arguments(name)).await?,
                json!({"error": format!("{name} needs a verified caller.")})
            );
        }
        assert_eq!(links(&client, &case).await?, None);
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
