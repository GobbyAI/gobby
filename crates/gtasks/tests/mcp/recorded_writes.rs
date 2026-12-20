//! Python's recorded MCP task writes, replayed with their recorded row deltas (order 5162).
//!
//! Every case runs its recording's own seed and call through the native tool fragments and is
//! held to the recorded answer and to the rows its `db_delta` names before and after the call.
//! Principals are seeded as the recorder seeds them, and the caller is the kind the recording
//! names: a session, an agent run or the operator's API key.
//!
//! `tasks_mcp_add_dependency_real_cycle` is answered by the gateway, which wraps the text its
//! tool raises. Here the raised text and the unchanged rows are checked; the envelope is
//! replayed under #25976.
//!
//! A test runs all its cases and reports every difference of each: the answer, the rows and the
//! progress frames are checked independently, so a differing answer hides no write. An
//! expectation here is never changed to what the native tool answers: a difference is a finding.

use std::collections::BTreeMap;

use anyhow::{Context, ensure};
use gobby_core::daemon_git::DaemonGit;
use gobby_core::mcp::ToolError;
use gobby_tasks::mcp::{claim_candidate_fragments, observed_files_candidate_fragments};

use super::claim::Activity;
use super::commit_links::Checkout;
use super::recorded_delta::{Unit, compare_delta, report, snapshot};
use super::update::update_registry;
use super::*;

struct Recorded {
    name: &'static str,
    project: &'static str,
    json: &'static str,
    sql: Option<&'static str>,
}

macro_rules! recorded {
    ($name:literal, $project:literal) => {
        Recorded {
            name: $name,
            project: $project,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: Some(include_str!(concat!(
                "../../../../tests/contracts/v3/seeds/",
                $name,
                ".sql"
            ))),
        }
    };
    ($name:literal, $project:literal, unseeded) => {
        Recorded {
            name: $name,
            project: $project,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: None,
        }
    };
}

/// The sessions a unit's masked ids stand for, where it masks more than the caller's.
const NAMED: [(&str, &str, [&str; 2]); 4] = [
    (
        "tasks_mcp_delegate_task_ok",
        "answer",
        ["receiver", "filer"],
    ),
    (
        "tasks_mcp_hand_off_task_claim_ok",
        "task_lifecycle_events",
        ["coordinator", "synthetic-recipient"],
    ),
    (
        "tasks_mcp_authority_force_claim",
        "tasks",
        ["synthetic-holder", "claimer"],
    ),
    (
        "tasks_mcp_authority_lineage_claim",
        "tasks",
        ["owner", "child"],
    ),
];

struct Principal {
    label: String,
    session: String,
    run: Option<String>,
}

/// A principal's session, variables and agent run, as `recorder_v3_seeds.py` writes them.
async fn seed_principal(
    client: &Client,
    case: &Recorded,
    principal: &Value,
    seq: i32,
) -> Result<Principal> {
    let label = principal["label"].as_str().context("principal label")?;
    let session: String = client
        .query_one(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES (gen_random_uuid(), $1, $2::text::uuid, 'claude', $3::text::uuid, 'active', $4)
             RETURNING id::text",
            &[
                &format!("{}/{label}", case.name),
                &MACHINE,
                &case.project,
                &seq,
            ],
        )
        .await?
        .get(0);
    let mut variables = json!({"_agent_type": principal["agent"]});
    for (name, value) in principal["variables"].as_object().into_iter().flatten() {
        variables[name] = value.clone();
    }
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&session, &variables],
        )
        .await?;
    let run = match principal["kind"].as_str() {
        Some("session") => None,
        Some("agent_run") => {
            let run: String = client
                .query_one(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                             provider, status, prompt)
                     VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $2::text::uuid,
                             'claude', 'running', 'synthetic')
                     RETURNING id::text",
                    &[&MACHINE, &session],
                )
                .await?
                .get(0);
            client
                .execute(
                    "UPDATE sessions SET agent_run_id = $2::text::uuid WHERE id = $1::text::uuid",
                    &[&session, &run],
                )
                .await?;
            Some(run)
        }
        other => anyhow::bail!("unknown principal kind {other:?}"),
    };
    Ok(Principal {
        label: label.to_owned(),
        session,
        run,
    })
}

async fn seed(
    client: &Client,
    case: &Recorded,
    recording: &Value,
) -> Result<(Vec<Principal>, Option<Checkout>)> {
    let manifest = parsed(include_str!("../../../../tests/contracts/v3/manifest.json"));
    let definitions = &manifest["startup"]["tasks_mcp"]["definitions"]["agents"];
    let mut principals: Vec<Principal> = Vec::new();
    let mut checkout = None;
    for step in recording["seed"].as_array().context("seed steps")? {
        if step.get("project").is_some() {
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                    &[&case.project, &case.name],
                )
                .await?;
            for agent in definitions.as_array().context("agent definitions")? {
                let name = agent["name"].as_str().context("definition name")?;
                client
                    .execute(
                        "INSERT INTO agent_definitions (id, project_id, name, definition_json,
                                                        enabled)
                         VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, true)",
                        &[&case.project, &name, &agent["definition"]],
                    )
                    .await?;
            }
        } else if let Some(principal) = step.get("principal") {
            let seq = i32::try_from(principals.len())? + 1;
            principals.push(seed_principal(client, case, principal, seq).await?);
        } else if let Some(history) = step.get("git") {
            let built = Checkout::build(history.as_str().context("git history")?)?;
            client
                .execute(
                    "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                     VALUES ($1::text::uuid, $2::text::uuid, $3)",
                    &[&MACHINE, &case.project, &built.0.to_str().context("path")?],
                )
                .await?;
            checkout = Some(built);
        } else {
            ensure!(step.get("sql").is_some(), "unknown seed step {step}");
            let sql = case
                .sql
                .context("the recording's seed SQL is not included")?;
            client.batch_execute(sql).await?;
        }
    }
    Ok((principals, checkout))
}

/// The call's context, and the caller's label when it has a session.
fn context(
    case: &Recorded,
    recording: &Value,
    principals: &[Principal],
) -> Result<(ToolContext, Option<String>)> {
    let credential = recording["credential"].as_str().context("credential")?;
    let Some((kind, label)) = credential.split_once(':') else {
        ensure!(credential == "operator", "unknown credential {credential}");
        let context = ToolContext {
            project_id: Some(case.project.to_owned()),
            machine_id: Some(MACHINE.to_owned()),
            caller: Some(ToolCaller::ApiKey {
                user_id: "operator".to_owned(),
            }),
            ..ToolContext::default()
        };
        return Ok((context, None));
    };
    let principal = principals
        .iter()
        .find(|principal| principal.label == label)
        .context("the credential's principal")?;
    let mut context = session_context(&principal.session, case.project);
    if kind == "agent_run" {
        ensure!(principal.run.is_some(), "{label} has no agent run");
        context.caller = Some(ToolCaller::Agent {
            session_id: principal.session.clone(),
            user_id: None,
            project_id: case.project.to_owned(),
            agent_run_id: principal.run.clone(),
        });
    } else {
        ensure!(kind == "session", "unknown credential {credential}");
    }
    Ok((context, Some(label.to_owned())))
}

/// The candidate fragments that serve `tool`.
fn tool_registry(
    url: &str,
    case: &Recorded,
    tool: &str,
    publisher: &Arc<ProgressPublisher>,
) -> Result<ToolRegistry> {
    let fragments = match tool {
        "update_task" => return update_registry(url, &Vacated::new(true)),
        "delete_task" => return delete_registry(url, &Vacated::new(true)),
        "add_dependency" | "remove_dependency" => write_fragments(pool(url)?),
        "update_observed_files" => {
            let git = DaemonGit::with_environment([
                ("PATH", "/usr/bin:/bin"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ]);
            observed_files_candidate_fragments(pool(url)?, Arc::new(git), MACHINE.to_owned())
        }
        _ => {
            // This recording's seed makes the database refuse the activity write.
            let marks = case.name != "tasks_mcp_claim_task_session_inactive";
            claim_candidate_fragments(
                pool(url)?,
                MACHINE.parse()?,
                Some(Arc::clone(publisher) as _),
                Some(ScriptedProbe::new(CheckoutState::Clean)),
                Some(Activity::new(url, marks)?),
            )
        }
    };
    Ok(registry(fragments)?)
}

/// Holds a unit's masked ids to the sessions the recording's own ids stood for.
fn check_named(
    case: &Recorded,
    unit: &str,
    ids: &BTreeMap<u64, String>,
    labels: &BTreeMap<String, String>,
    caller: Option<&str>,
    differences: &mut Vec<String>,
) {
    let named: Vec<&str> = ids
        .values()
        .map(|id| labels.get(id).map_or(id.as_str(), String::as_str))
        .collect();
    let several = NAMED
        .iter()
        .find(|(name, at, _)| *name == case.name && *at == unit);
    let expected: Vec<&str> = match several {
        Some((_, _, sessions)) => sessions.to_vec(),
        None if ids.is_empty() => Vec::new(),
        None => caller.into_iter().collect(),
    };
    if named != expected {
        differences.push(format!("{unit} names {named:?}, recorded {expected:?}"));
    }
}

/// Takes the `worked_on` link out of the recorded `session_tasks` rows. Python's after-tool
/// observer writes it after the tool returns, so the tool alone must write the other rows and not
/// this one; the observer's row is replayed through the gateway under #25976 (ruling 356c3eda).
fn observer_row_removed(recording: &mut Value) -> Result<()> {
    let entries = recording["db_delta"].as_array_mut().context("db_delta")?;
    let links = entries
        .iter_mut()
        .find(|entry| entry["table"] == "session_tasks")
        .context("no recorded session_tasks rows")?;
    let added = links["recorded"]["added"]
        .as_array_mut()
        .context("session_tasks added")?;
    let count = added.len();
    added.retain(|row| row["action"] != "worked_on");
    ensure!(
        added.len() + 1 == count,
        "the recording holds no single worked_on link"
    );
    Ok(())
}

/// Replays one case and adds its differences to `differences`. An `Err` is a broken recording or
/// a failed query, not a difference.
async fn replay_recorded(
    client: &Client,
    url: &str,
    case: &Recorded,
    differences: &mut Vec<String>,
) -> Result<()> {
    let mut recording = parsed(case.json);
    ensure!(
        recording["name"] == case.name,
        "the file holds another case"
    );
    if case.name == "tasks_mcp_authority_lineage_claim" {
        observer_row_removed(&mut recording)?;
    }
    let (principals, _checkout) = seed(client, case, &recording).await?;
    let (context, caller) = context(case, &recording, &principals)?;
    let prefix = format!("{}/", case.name);
    let labels: BTreeMap<String, String> = client
        .query(
            "SELECT id::text, external_id FROM sessions WHERE project_id = $1::text::uuid",
            &[&case.project],
        )
        .await?
        .iter()
        .map(|row| {
            let external: String = row.get(1);
            let label = external.strip_prefix(&prefix).unwrap_or(&external);
            (row.get(0), label.to_owned())
        })
        .collect();

    let invocation = &recording["invocation"];
    let server = invocation["server"].as_str().context("server")?;
    let tool = invocation["tool"].as_str().context("tool")?;
    let publisher = Arc::new(ProgressPublisher::default());
    let registry = tool_registry(url, case, tool, &publisher)?;
    let entries = recording["db_delta"].as_array().context("db_delta")?;
    ensure!(!entries.is_empty(), "no recorded delta");
    let effects = recording["side_effects"]
        .as_array()
        .context("side effects")?;
    ensure!(
        effects.iter().all(|effect| effect["recorded"] == json!([])),
        "recorded frames are not compared here"
    );
    let mut before = Vec::new();
    for entry in entries {
        before.push(snapshot(client, entry).await?);
    }
    let output = registry
        .call(server, tool, context, invocation["arguments"].clone())
        .await;

    let response = &recording["response"];
    let raises = response["error_code"] == "EXECUTION_ERROR";
    match output {
        Err(ToolError::Failed { message, .. })
            if raises && response["error"] == message.as_str() => {}
        Ok(answer) if !raises => {
            let mut answered = Unit::answer("+00:00");
            answered.compare("answer", response, &rest_payload(answer));
            let ids = answered.finish("answer", differences);
            check_named(
                case,
                "answer",
                &ids,
                &labels,
                caller.as_deref(),
                differences,
            );
        }
        other => differences.push(format!("answered {other:?}, recorded {response}")),
    }
    for (entry, before) in entries.iter().zip(&before) {
        let after = snapshot(client, entry).await?;
        let ids = compare_delta(entry, before, &after, differences)?;
        let table = entry["table"].as_str().context("delta table")?;
        check_named(case, table, &ids, &labels, caller.as_deref(), differences);
    }
    let frames = published(&publisher);
    if !frames.is_empty() {
        differences.push(format!("published {frames:?}, recorded no frames"));
    }
    Ok(())
}

fn replay_all(cases: &[Recorded]) -> Result<()> {
    with_database_url(async |url, client| {
        seed_machine(&client).await?;
        let mut replayed = Vec::new();
        for case in cases {
            let mut differences = Vec::new();
            if let Err(error) = replay_recorded(&client, &url, case, &mut differences).await {
                differences.push(format!("{error:#}"));
            }
            replayed.push((case.name, differences));
        }
        report(&replayed)
    })
}

#[test]
fn session_claims_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!(
            "tasks_mcp_claim_task_ok",
            "39157878-b51f-5d8b-8ad7-5db7238c7b3c"
        ),
        recorded!(
            "tasks_mcp_claim_task_session_inactive",
            "e214ec0a-fb89-5465-b9f8-790d17b7fb1e"
        ),
        recorded!(
            "tasks_mcp_claim_fence_allowed",
            "38e8efd8-818b-547b-9cd4-5401196c6911"
        ),
        recorded!(
            "tasks_mcp_authority_force_claim",
            "763f3461-a04e-56ed-9115-959aceb50489"
        ),
        recorded!(
            "tasks_mcp_authority_claim_scope_in_claim_foreign",
            "c2dc12ea-b525-5d6c-83ea-e6f1a91d43b6"
        ),
        recorded!(
            "tasks_mcp_authority_claim_scope_out_claim_foreign",
            "8835d144-59c9-594a-964c-d96e147d3d01"
        ),
        recorded!(
            "tasks_mcp_authority_coordinator_claim_foreign",
            "438aa0bc-782a-5d78-a1a0-cb60a635a4c7"
        ),
    ])
}

/// Claims by an agent run or with no session: the RED evidence of orders 5167 and 5168.
#[test]
fn other_callers_claims_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!(
            "tasks_mcp_authority_lineage_claim",
            "f3354a0b-fd10-5f00-8bf6-fc74377c55e9"
        ),
        recorded!(
            "tasks_mcp_authority_seat_claims_claim_foreign",
            "843bcfa9-02e7-5bd3-b38a-51b9946c049d"
        ),
        recorded!(
            "tasks_mcp_authority_no_session_context_claim",
            "23a6562a-b3a1-5808-9d72-ff9400ff6eb7"
        ),
    ])
}

#[test]
fn claim_transfers_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!(
            "tasks_mcp_delegate_task_ok",
            "429a68f5-7ca5-57a3-ad3d-f42679ba8a5b"
        ),
        recorded!(
            "tasks_mcp_hand_off_task_claim_ok",
            "731899c6-c82e-59a8-8d36-dc90ecca1274"
        ),
        recorded!(
            "tasks_mcp_release_task_claim_ok",
            "a91f2024-4be9-5971-ac96-2cbcd40ba8bf"
        ),
        recorded!(
            "tasks_mcp_authority_coordinator_release_foreign",
            "8f06c81b-a323-5621-b790-a7368c1a09c1"
        ),
        recorded!(
            "tasks_mcp_authority_owner_release",
            "6c195e1a-7ecd-5009-a960-67aa20814f57"
        ),
        recorded!(
            "tasks_mcp_authority_releaser_release_foreign",
            "9fb84371-4efa-5326-83e1-dcaa8f58d625"
        ),
        recorded!(
            "tasks_mcp_authority_releaser_release_own",
            "8b688198-b5bd-5921-b9c4-fa6e5fd0c673"
        ),
    ])
}

#[test]
fn lifecycle_calls_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!(
            "tasks_mcp_escalate_task_ok",
            "bd50356f-8eac-5ff2-ae16-f0011319ebc0"
        ),
        recorded!(
            "tasks_mcp_de_escalate_task_ok",
            "70a1da05-eece-5450-84c5-22902a006670"
        ),
        recorded!(
            "tasks_mcp_reopen_task_ok",
            "ca1aa75d-574b-5a36-b032-22f65dde6101"
        ),
        recorded!(
            "tasks_mcp_delete_task_ok",
            "c9f03b67-8254-555d-a5db-2fc93c3d685b"
        ),
        recorded!(
            "tasks_mcp_authority_owner_update",
            "fccad953-1b0b-5416-8948-3acf82ba548d"
        ),
        recorded!(
            "tasks_mcp_link_task_to_session_ok",
            "d277d2d3-9fdc-53b0-91c1-eb20e0b16889"
        ),
        recorded!(
            "tasks_mcp_link_task_to_session_claim_authority_required",
            "735d36e0-13f6-5d7c-8047-8b783e0b4432"
        ),
    ])
}

#[test]
fn dependency_calls_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!(
            "tasks_mcp_add_dependency_ok",
            "fbe0bf14-b580-5421-b692-c242df064d1f"
        ),
        recorded!(
            "tasks_mcp_add_dependency_self",
            "e33ce675-26ef-50fc-8a05-1ba8074f8317"
        ),
        recorded!(
            "tasks_mcp_add_dependency_real_cycle",
            "05fefa36-1296-5035-82a1-5ecb07459c23"
        ),
        recorded!(
            "tasks_mcp_remove_dependency_ok",
            "14123746-66fe-5ed0-80c2-d6f81ac33db5"
        ),
        recorded!(
            "tasks_mcp_remove_dependency_missing_edge",
            "96cf567e-5d57-5232-a6e2-19c7854b5c8a"
        ),
        recorded!(
            "tasks_mcp_remove_dependency_missing_task",
            "22eadfc4-c8f2-5637-947a-6897da205bd6",
            unseeded
        ),
    ])
}

#[test]
fn observed_files_calls_replay_pythons_recorded_rows() -> Result<()> {
    replay_all(&[
        recorded!(
            "tasks_mcp_update_observed_files_ok",
            "9b345d2a-f219-5a2c-a5ab-f670a31c70f6"
        ),
        recorded!(
            "tasks_mcp_update_observed_files_not_found",
            "6db3d90c-451a-536f-b698-b9327868e931",
            unseeded
        ),
    ])
}
