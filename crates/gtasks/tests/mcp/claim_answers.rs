//! `claim_task`'s answers, and the adoption of edits made before a claim (RED 4464, #26702).
//!
//! The answers follow `claim_task` (`mcp_proxy/tools/tasks/_lifecycle_claim.py:58-250`):
//! another project's task is named before the session is confirmed; a closed task and another
//! session's claim answer after it; `force`, or a live agent run of the task that links the two
//! sessions, takes the claim over; and a claim of the task already selected says so.
//!
//! Adoption follows `select_task_claim` (`workflows/state_manager.py:576-600`), for `claim_task`
//! and for `create_task` with `claim=true`. Valid pending entries outside the trusted observation
//! settle without attribution. A ledger that changes while it is read still refuses the claim.

use std::collections::{BTreeMap, BTreeSet};

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_tasks::mcp::create_candidate_fragment;
use gobby_tasks::write::claim_transfer::{Fingerprint, FingerprintRead};

use super::claim::{Activity, seed_variables, status_of, variables_of};
use super::update::{insert_definitions, insert_session, seed_recorded};
use super::*;

macro_rules! claim_case {
    ($name:literal, $project:literal, $sql:expr) => {
        Case {
            name: $name,
            project: $project,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: $sql,
        }
    };
}

macro_rules! claim_seed {
    ($name:literal) => {
        include_str!(concat!(
            "../../../../tests/contracts/v3/seeds/",
            $name,
            ".sql"
        ))
    };
}

pub(super) const PROJECT: &str = "da100000-0000-4000-8000-000000000001";
/// Sessions of [`PROJECT`], `#1` and `#2`.
pub(super) const CALLER: &str = "da100000-0000-4000-8000-000000000011";
pub(super) const OWNER: &str = "da100000-0000-4000-8000-000000000012";
/// Open tasks of [`PROJECT`], `#1` and `#2`.
pub(super) const TASK: &str = "da100000-0000-4000-8000-000000000021";
const OTHER_TASK: &str = "da100000-0000-4000-8000-000000000022";
/// The project the recorded cross-project claim names, `uuid5(<recorder namespace>, "<case>/peer")`.
const RECORDED_PEER: &str = "4b363037-e10b-5ca4-a66f-335699d005c0";

const CHECKOUT: &str = "/synthetic/checkout";
const OTHER_CHECKOUT: &str = "/synthetic/other";

/// Binds [`CALLER`] to `checkout` and reads every file there as `digest-<path>`. With `drift`
/// it runs that statement, which changes one row, while it answers; `unreadable`, the read
/// itself answers nothing.
struct Probe {
    checkout: Option<&'static str>,
    unreadable: bool,
    drift: Option<(Arc<Pool>, String)>,
}

impl Probe {
    fn bound(checkout: &'static str) -> Arc<dyn CheckoutProbe> {
        Arc::new(Self {
            checkout: Some(checkout),
            unreadable: false,
            drift: None,
        })
    }
}

impl CheckoutProbe for Probe {
    fn holder_checkout<'a>(&'a self, _evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        Box::pin(async { CheckoutState::Unresolved })
    }

    fn recipient_checkout<'a>(&'a self, recipient: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            self.checkout
                .filter(|_| recipient == CALLER)
                .map(str::to_owned)
        })
    }

    fn recipient_fingerprints<'a>(
        &'a self,
        _root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, FingerprintRead> {
        Box::pin(async move {
            if self.unreadable {
                return FingerprintRead::Unavailable;
            }
            if let Some((pool, statement)) = &self.drift {
                let client = pool.get().await.expect("the drift connection");
                let written = client
                    .execute(statement.as_str(), &[])
                    .await
                    .expect("the drift write");
                assert_eq!(written, 1);
            }
            FingerprintRead::Observed(BTreeMap::from_iter(
                paths
                    .iter()
                    .map(|path| (path.clone(), Fingerprint::Present(format!("digest-{path}")))),
            ))
        })
    }
}

pub(super) async fn seed(client: &Client) -> Result<()> {
    seed_machine(client).await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'claim answers')",
            &[&PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&MACHINE, &PROJECT, &CHECKOUT],
        )
        .await?;
    for (session, seq) in [(CALLER, 1), (OWNER, 2)] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                       seq_num)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', $4)",
                &[&session, &MACHINE, &PROJECT, &seq],
            )
            .await?;
    }
    for (task, seq) in [(TASK, 1), (OTHER_TASK, 2)] {
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache)
                 VALUES ($1::text::uuid, $2::text::uuid, 'claim fixture', $3, $3::int::text)",
                &[&task, &PROJECT, &seq],
            )
            .await?;
    }
    Ok(())
}

/// [`seed`], with [`TASK`] claimed by and selected for [`OWNER`].
async fn seed_owned(client: &Client) -> Result<()> {
    seed(client).await?;
    client
        .execute(
            "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
            &[&TASK, &OWNER],
        )
        .await?;
    seed_variables(
        client,
        OWNER,
        &json!({"claimed_tasks": {TASK: "#1"}, "task_claimed": true, "active_task_id": TASK}),
    )
    .await
}

/// [`CALLER`]'s ledger with pending edits, each `(root, path, digest)`, all still dirty.
async fn seed_edits(client: &Client, edits: &[(&str, &str, &str)]) -> Result<()> {
    let mut variables = json!({"session_unclaimed_edits": {}, "session_dirty_file_checkouts": {}});
    for (root, path, digest) in edits {
        variables["session_unclaimed_edits"][root][path] =
            json!({"digest": digest, "edited_at": 7.5});
        let dirty = &mut variables["session_dirty_file_checkouts"][root];
        match dirty.as_array_mut() {
            Some(paths) => paths.push(json!(path)),
            None => *dirty = json!([path]),
        }
    }
    seed_variables(client, CALLER, &variables).await
}

/// Everything a refused claim leaves unchanged. The session's own status is not part of it: its
/// confirmation commits first.
async fn snapshot(client: &Client) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT 'task ' || to_jsonb(t)::text FROM tasks t
             UNION ALL SELECT 'link ' || to_jsonb(s)::text FROM session_tasks s
             UNION ALL SELECT 'event ' || to_jsonb(e)::text FROM task_lifecycle_events e
             UNION ALL SELECT 'variables ' || to_jsonb(v)::text FROM session_variables v
             ORDER BY 1",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

fn claim_registry(url: &str, probe: Option<Arc<dyn CheckoutProbe>>) -> Result<ToolRegistry> {
    Ok(registry(gobby_tasks::mcp::claim_candidate_fragments(
        pool(url)?,
        MACHINE.parse()?,
        None,
        probe,
        Some(Activity::new(url, true)?),
    ))?)
}

fn create_registry(url: &str, probe: Option<Arc<dyn CheckoutProbe>>) -> Result<ToolRegistry> {
    Ok(registry(vec![create_candidate_fragment(
        pool(url)?,
        MACHINE.parse()?,
        config_channel(ConfigEpoch::unpublished()).1,
        Some(Activity::new(url, true)?),
        probe,
    )])?)
}

/// Call `tool` and answer as the REST transport does; an error the registry raises answers
/// `{"raised": <its text>}`, so an assertion reports it.
async fn answer(
    registry: &ToolRegistry,
    tool: &str,
    context: ToolContext,
    arguments: Value,
) -> Value {
    match registry.call(TASKS, tool, context, arguments).await {
        Ok(output) => rest_payload(output),
        Err(error) => json!({"raised": error.to_string()}),
    }
}

async fn claim(registry: &ToolRegistry, arguments: Value) -> Value {
    answer(
        registry,
        "claim_task",
        session_context(CALLER, PROJECT),
        arguments,
    )
    .await
}

/// Compare an answer and its text: an agent reads JSON text, so the key order is part of it.
fn assert_answer(answer: &Value, expected: &Value, name: &str) {
    assert_eq!(answer, expected, "{name}");
    assert_eq!(answer.to_string(), expected.to_string(), "{name}");
}

fn claimed(task: &str, reference: &str) -> Value {
    json!({"success": true, "result": {
        "task_id": task, "ref": reference, "title": "claim fixture", "review_fail_count": 0,
    }})
}

/// Python's text for a claim `owner` holds (`_lifecycle_claim.py:163-178`).
fn conflict(owner: &str) -> Value {
    json!({
        "success": false,
        "status": "error",
        "error": "Task already claimed by another session",
        "error_code": "TASK_CLAIM_CONFLICT",
        "claimed_by": owner,
        "message": format!(
            "Task is already claimed by session '{owner}'. Use force=True to override."
        ),
    })
}

/// The ledger changed while its edits were read (ruling 54361844, question 2).
fn edits_changed() -> Value {
    json!({
        "success": false,
        "status": "error",
        "error": "The session's pending edits changed during the claim. No task or claim changes were saved.",
        "error_code": "PENDING_EDITS_CHANGED",
    })
}

/// [`CALLER`]'s ledger once `task` adopted `kept.rs`: `changed.rs` stays out, and nothing is
/// pending.
async fn assert_adopted(client: &Client, task: &str) -> Result<()> {
    let variables = variables_of(client, CALLER).await?;
    for (name, expected) in [
        ("session_unclaimed_edits", Value::Null),
        ("active_task_id", json!(task)),
        ("task_edited_files", json!({task: ["kept.rs"]})),
        (
            "task_edited_file_checkouts",
            json!({task: {CHECKOUT: ["kept.rs"]}}),
        ),
        (
            "task_edited_checkout_hashes",
            json!({task: {CHECKOUT: {"kept.rs": "digest-kept.rs"}}}),
        ),
        (
            "task_live_edit_starts",
            json!({task: {CHECKOUT: {"kept.rs": 7.5}}}),
        ),
    ] {
        assert_eq!(variables[name], expected, "{name}");
    }
    Ok(())
}

/// Replay one recorded refusal: the whole answer, and nothing written.
fn replay_refusal(case: &Case, peer: Option<&str>) -> Result<()> {
    with_database_url(async |url, client| {
        let (mut context, _policy) = seed_recorded(&client, case, peer).await?;
        if matches!(context.caller, Some(ToolCaller::Agent { .. })) {
            let child = context.session_id.clone().expect("the child's session");
            context = spawn_run(&client, case.project, &child, None).await?;
        }
        let recording = parsed(case.json);
        let before = snapshot(&client).await?;
        let registry = claim_registry(&url, None)?;
        let arguments = recording["invocation"]["arguments"].clone();
        let answer = answer(&registry, "claim_task", context, arguments).await;
        assert_answer(&answer, &recording["response"], case.name);
        assert_eq!(snapshot(&client).await?, before, "{}", case.name);
        Ok(())
    })
}

#[test]
fn claim_task_replays_pythons_closed_answer() -> Result<()> {
    let case = claim_case!(
        "tasks_mcp_claim_task_task_closed",
        "4be120f9-02de-580b-ad14-26a1126ac102",
        claim_seed!("tasks_mcp_claim_task_task_closed")
    );
    replay_refusal(&case, None)
}

#[test]
fn claim_task_replays_pythons_conflict_answer() -> Result<()> {
    let case = claim_case!(
        "tasks_mcp_claim_task_claim_conflict",
        "c7187053-afe9-5d2e-ad70-f84183546140",
        claim_seed!("tasks_mcp_claim_task_claim_conflict")
    );
    replay_refusal(&case, None)
}

#[test]
fn claim_task_replays_pythons_cross_project_answer() -> Result<()> {
    let case = claim_case!(
        "tasks_mcp_claim_task_cross_project",
        "69d72191-29bc-5f2e-843a-f8aca83d3149",
        claim_seed!("tasks_mcp_claim_task_cross_project")
    );
    replay_refusal(&case, Some(RECORDED_PEER))
}

#[test]
fn claim_task_replays_pythons_missing_task_answer() -> Result<()> {
    let case = claim_case!(
        "tasks_mcp_claim_task_task_not_found",
        "039f8309-364e-5577-81a4-11c3609ca1d0",
        ""
    );
    replay_refusal(&case, None)
}

/// Python confirms the session before it reads the task's closure or owner, so a refused claim
/// still leaves a paused session active.
#[test]
fn claim_task_keeps_the_confirmed_activity_when_it_refuses() -> Result<()> {
    with_database_url(async |url, client| {
        seed_owned(&client).await?;
        client
            .execute(
                "UPDATE sessions SET status = 'paused' WHERE id = $1::text::uuid",
                &[&CALLER],
            )
            .await?;
        let before = snapshot(&client).await?;
        let registry = claim_registry(&url, None)?;
        let answer = claim(&registry, json!({"task_id": "#1", "force": false})).await;
        assert_answer(&answer, &conflict(OWNER), "another session's claim");
        assert_eq!(status_of(&client, CALLER).await?, "active");
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

/// `force` takes the claim from any session (ruling 54361844, question 3), and the earlier
/// owner's selection goes with it. A closed task stays closed to it.
#[test]
fn claim_task_with_force_takes_another_sessions_claim() -> Result<()> {
    with_database_url(async |url, client| {
        seed_owned(&client).await?;
        let registry = claim_registry(&url, None)?;
        let answer = claim(&registry, json!({"task_id": "#1", "force": true})).await;
        assert_answer(&answer, &claimed(TASK, "#1"), "forced");
        assert_eq!(task_owner(&client, TASK).await?.as_deref(), Some(CALLER));
        let owner = variables_of(&client, OWNER).await?;
        assert_eq!(owner["claimed_tasks"], json!({}));
        assert_eq!(owner["active_task_id"], Value::Null);
        let caller = variables_of(&client, CALLER).await?;
        assert_eq!(caller["claimed_tasks"], json!({TASK: "#1"}));
        assert_eq!(caller["active_task_id"], TASK);

        client
            .execute(
                "UPDATE tasks SET closed_at = now(), closed_reason = 'done'
                 WHERE id = $1::text::uuid",
                &[&OTHER_TASK],
            )
            .await?;
        let answer = claim(&registry, json!({"task_id": "#2", "force": true})).await;
        let expected = json!({
            "success": false,
            "status": "error",
            "error": format!("Cannot claim task {OTHER_TASK}: task is closed"),
            "error_code": "TASK_CLOSED",
        });
        assert_answer(&answer, &expected, "forced on a closed task");
        Ok(())
    })
}

/// `has_delegated_agent_run` (`_authorization.py:30-80`): a pending or running agent run of
/// this task that links the two sessions, either way round, lets the claim move without `force`.
#[test]
fn claim_task_moves_a_claim_along_a_live_agent_run() -> Result<()> {
    with_database_url(async |url, client| {
        seed_owned(&client).await?;
        let registry = claim_registry(&url, None)?;
        for (name, parent, child, task, status, admitted) in [
            ("an ended run", OWNER, CALLER, TASK, "completed", false),
            (
                "another task's run",
                OWNER,
                CALLER,
                OTHER_TASK,
                "running",
                false,
            ),
            ("the owner's child", OWNER, CALLER, TASK, "running", true),
            ("the owner's parent", CALLER, OWNER, TASK, "pending", true),
        ] {
            client
                .batch_execute(&format!(
                    "DELETE FROM agent_runs;
                     UPDATE tasks SET claimed_by_session_id = '{OWNER}' WHERE id = '{TASK}';
                     INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                             provider, status, prompt, task_id)
                     VALUES (gen_random_uuid(), '{MACHINE}', '{parent}', '{child}', 'codex',
                             '{status}', 'fixture', '{task}');"
                ))
                .await?;
            let answer = claim(&registry, json!({"task_id": "#1"})).await;
            // The second admitted claim finds the task still selected from the first, but under
            // another owner, so it is not "already claimed" either.
            let (expected, owner) = if admitted {
                (claimed(TASK, "#1"), CALLER)
            } else {
                (conflict(OWNER), OWNER)
            };
            assert_answer(&answer, &expected, name);
            assert_eq!(
                task_owner(&client, TASK).await?.as_deref(),
                Some(owner),
                "{name}"
            );
        }
        Ok(())
    })
}

/// Only a claim of the task the session holds and has selected is `already_claimed`; claiming
/// another owned task selects it instead.
#[test]
fn claim_task_says_when_the_task_is_already_selected() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let registry = claim_registry(&url, None)?;
        for (name, task, reference, selected) in [
            ("first claim", TASK, "#1", false),
            ("same task again", TASK, "#1", true),
            ("another task", OTHER_TASK, "#2", false),
            ("back to the first", TASK, "#1", false),
        ] {
            let mut expected = claimed(task, reference);
            if selected {
                expected["result"]["already_claimed"] = json!(true);
                expected["result"]["message"] = json!(format!(
                    "Task {reference} is selected. Use claim_task to select another owned task."
                ));
            }
            let answer = claim(&registry, json!({"task_id": reference})).await;
            assert_answer(&answer, &expected, name);
            let variables = variables_of(&client, CALLER).await?;
            assert_eq!(variables["active_task_id"], task, "{name}");
        }
        Ok(())
    })
}

#[test]
fn claim_task_adopts_the_unchanged_edits_made_before_it() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        seed_edits(
            &client,
            &[
                (CHECKOUT, "kept.rs", "digest-kept.rs"),
                (CHECKOUT, "changed.rs", "an earlier digest"),
            ],
        )
        .await?;
        let registry = claim_registry(&url, Some(Probe::bound(CHECKOUT)))?;
        let answer = claim(&registry, json!({"task_id": "#1"})).await;
        assert_answer(&answer, &claimed(TASK, "#1"), "claimed");
        assert_eq!(task_owner(&client, TASK).await?.as_deref(), Some(CALLER));
        assert_adopted(&client, TASK).await
    })
}

#[test]
fn claim_in_another_checkout_preserves_the_earlier_tasks_attribution() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let first = claim_registry(&url, Some(Probe::bound(CHECKOUT)))?;
        let answer = claim(&first, json!({"task_id": "#1"})).await;
        assert_answer(&answer, &claimed(TASK, "#1"), "first claim");

        let mut before = variables_of(&client, CALLER).await?;
        before["task_live_edit_starts"] = json!({TASK: {CHECKOUT: {"kept.rs": 7.5}}});
        before["task_edited_checkout_times"] = json!({TASK: {CHECKOUT: {"kept.rs": 8.5}}});
        before["task_edited_file_checkouts"] = json!({TASK: {CHECKOUT: ["kept.rs"]}});
        before["task_edited_file_checkouts_history"] = json!({TASK: {CHECKOUT: ["kept.rs"]}});
        before["session_unclaimed_edits"] = json!({
            OTHER_CHECKOUT: {"later.rs": {"digest": "digest-later.rs", "edited_at": 9.5}},
        });
        before["session_dirty_file_checkouts"] =
            json!({CHECKOUT: ["kept.rs"], OTHER_CHECKOUT: ["later.rs"]});
        let seeded = client
            .execute(
                "UPDATE session_variables SET variables = $2 WHERE session_id = $1::text::uuid",
                &[&CALLER, &before],
            )
            .await?;
        assert_eq!(seeded, 1);
        let before = variables_of(&client, CALLER).await?;

        let rebound = client
            .execute(
                "UPDATE project_checkouts SET root_path = $3
                 WHERE project_id = $1::text::uuid AND machine_id = $2::text::uuid",
                &[&PROJECT, &MACHINE, &OTHER_CHECKOUT],
            )
            .await?;
        assert_eq!(rebound, 1);
        let later = claim_registry(&url, Some(Probe::bound(OTHER_CHECKOUT)))?;
        let answer = claim(&later, json!({"task_id": "#2"})).await;
        assert_answer(&answer, &claimed(OTHER_TASK, "#2"), "later claim");
        let after = variables_of(&client, CALLER).await?;
        assert_eq!(after["active_task_id"], OTHER_TASK);
        assert!(after["session_unclaimed_edits"].is_null());
        assert_eq!(task_owner(&client, TASK).await?.as_deref(), Some(CALLER));
        assert_eq!(
            task_owner(&client, OTHER_TASK).await?.as_deref(),
            Some(CALLER)
        );
        for (key, expected_later) in [
            ("task_live_edit_starts", json!({"later.rs": 9.5})),
            ("task_edited_checkout_times", json!({"later.rs": 9.5})),
            ("task_edited_file_checkouts", json!(["later.rs"])),
            ("task_edited_file_checkouts_history", json!(["later.rs"])),
        ] {
            assert_eq!(
                after[key][TASK][CHECKOUT], before[key][TASK][CHECKOUT],
                "{key}"
            );
            assert_eq!(
                after[key][OTHER_TASK],
                json!({OTHER_CHECKOUT: expected_later}),
                "{key}"
            );
        }
        Ok(())
    })
}

#[test]
fn create_task_adopts_the_unchanged_edits_made_before_its_claim() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        seed_edits(
            &client,
            &[
                (CHECKOUT, "kept.rs", "digest-kept.rs"),
                (CHECKOUT, "changed.rs", "an earlier digest"),
            ],
        )
        .await?;
        let registry = create_registry(&url, Some(Probe::bound(CHECKOUT)))?;
        let arguments = json!({"title": "Adopting", "category": "code", "claim": true});
        let context = session_context(CALLER, PROJECT);
        let answer = answer(&registry, "create_task", context, arguments).await;
        assert_eq!(answer["success"], true, "{answer}");
        let task = answer["result"]["id"].as_str().expect("the new task's id");
        assert_eq!(task_owner(&client, task).await?.as_deref(), Some(CALLER));
        assert_adopted(&client, task).await
    })
}

/// A claim settles pending entries that cannot be attributed from a trusted checkout read.
#[test]
fn edits_that_cannot_be_read_settle_without_attribution() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let here = (CHECKOUT, "kept.rs", "digest-kept.rs");
        let committed = (OTHER_CHECKOUT, "committed.rs", "committed-digest");
        let vanished = (OTHER_CHECKOUT, "vanished.rs", "last-digest");
        let unbound: Arc<dyn CheckoutProbe> = Arc::new(Probe {
            checkout: None,
            unreadable: false,
            drift: None,
        });
        let unreadable: Arc<dyn CheckoutProbe> = Arc::new(Probe {
            checkout: Some(CHECKOUT),
            unreadable: true,
            drift: None,
        });
        for (name, edits, probe) in [
            (
                "another checkout",
                vec![committed, vanished],
                Some(Probe::bound(CHECKOUT)),
            ),
            ("no probe", vec![here], None),
            ("no bound checkout", vec![here], Some(unbound)),
            ("an unavailable read", vec![here], Some(unreadable)),
        ] {
            let claiming = claim_registry(&url, probe.clone())?;
            let creating = create_registry(&url, probe)?;
            for tool in ["claim_task", "create_task"] {
                client
                    .execute(
                        "DELETE FROM session_variables WHERE session_id = $1::text::uuid",
                        &[&CALLER],
                    )
                    .await?;
                seed_edits(&client, &edits).await?;
                let before = variables_of(&client, CALLER).await?;
                let answer = if tool == "claim_task" {
                    claim(&claiming, json!({"task_id": "#1"})).await
                } else {
                    answer(
                        &creating,
                        tool,
                        session_context(CALLER, PROJECT),
                        json!({"title": "Settled", "category": "code", "claim": true}),
                    )
                    .await
                };
                assert_eq!(answer["success"], true, "{name}, {tool}: {answer}");
                let variables = variables_of(&client, CALLER).await?;
                let task = variables["active_task_id"].as_str().expect("selected task");
                assert_eq!(task_owner(&client, task).await?.as_deref(), Some(CALLER));
                assert!(variables["session_unclaimed_edits"].is_null());
                assert!(variables["task_edited_file_checkouts"][task].is_null());
                assert_eq!(
                    variables["session_dirty_file_checkouts"],
                    before["session_dirty_file_checkouts"]
                );
            }
        }
        Ok(())
    })
}

/// A project root moved while the edits are read refuses both tools, and no task, claim or
/// ledger change is saved. The hand-off's tests cover the other ways a binding moves.
#[test]
fn a_checkout_that_moves_while_edits_are_read_refuses_the_claim() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        seed_edits(&client, &[(CHECKOUT, "kept.rs", "digest-kept.rs")]).await?;
        let moved = format!(
            "UPDATE project_checkouts SET root_path = '{OTHER_CHECKOUT}', updated_at = now()
             WHERE machine_id = '{MACHINE}' AND project_id = '{PROJECT}'"
        );
        let probe: Arc<dyn CheckoutProbe> = Arc::new(Probe {
            checkout: Some(CHECKOUT),
            unreadable: false,
            drift: Some((pool(&url)?, moved)),
        });
        let claiming = claim_registry(&url, Some(Arc::clone(&probe)))?;
        let creating = create_registry(&url, Some(probe))?;
        let before = snapshot(&client).await?;
        for tool in ["claim_task", "create_task"] {
            client
                .execute(
                    "UPDATE project_checkouts SET root_path = $2
                     WHERE project_id = $1::text::uuid",
                    &[&PROJECT, &CHECKOUT],
                )
                .await?;
            let answer = if tool == "claim_task" {
                claim(&claiming, json!({"task_id": "#1"})).await
            } else {
                let arguments = json!({"title": "Refused", "category": "code", "claim": true});
                let context = session_context(CALLER, PROJECT);
                answer(&creating, tool, context, arguments).await
            };
            assert_answer(&answer, &edits_changed(), tool);
            assert_eq!(snapshot(&client).await?, before, "{tool}");
        }
        Ok(())
    })
}

/// A pending edit recorded while the others are read refuses both tools, and only that edit is
/// new afterwards.
#[test]
fn edits_that_change_while_they_are_read_refuse_the_claim() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let later = format!(
            "UPDATE session_variables SET variables = jsonb_set(variables,
                 ARRAY['session_unclaimed_edits', '{CHECKOUT}', 'later.rs'],
                 '{{\"digest\": \"digest-later.rs\", \"edited_at\": 9.5}}'::jsonb)
             WHERE session_id = '{CALLER}'"
        );
        let probe: Arc<dyn CheckoutProbe> = Arc::new(Probe {
            checkout: Some(CHECKOUT),
            unreadable: false,
            drift: Some((pool(&url)?, later)),
        });
        let claiming = claim_registry(&url, Some(Arc::clone(&probe)))?;
        let creating = create_registry(&url, Some(probe))?;
        for tool in ["claim_task", "create_task"] {
            client.execute("DELETE FROM session_variables", &[]).await?;
            seed_edits(&client, &[(CHECKOUT, "kept.rs", "digest-kept.rs")]).await?;
            let mut expected = variables_of(&client, CALLER).await?;
            expected["session_unclaimed_edits"][CHECKOUT]["later.rs"] =
                json!({"digest": "digest-later.rs", "edited_at": 9.5});
            let answer = if tool == "claim_task" {
                claim(&claiming, json!({"task_id": "#1"})).await
            } else {
                let arguments = json!({"title": "Refused", "category": "code", "claim": true});
                let context = session_context(CALLER, PROJECT);
                answer(&creating, tool, context, arguments).await
            };
            assert_answer(&answer, &edits_changed(), tool);
            assert_eq!(variables_of(&client, CALLER).await?, expected, "{tool}");
            assert_eq!(task_owner(&client, TASK).await?, None, "{tool}");
            assert!(session_task_links(&client).await?.is_empty(), "{tool}");
            let tasks: i64 = client
                .query_one("SELECT count(*) FROM tasks", &[])
                .await?
                .get(0);
            assert_eq!(tasks, 2, "{tool}");
        }
        Ok(())
    })
}

/// The session that spawned a run whose parent no recording names.
const SPAWNER: &str = "da100000-0000-4000-8000-000000000013";

/// Make `child` a spawned session: its running agent run, spawned by `lineage`'s session for
/// `lineage`'s task, or by [`SPAWNER`] for none. Answers the context of a call by that run.
async fn spawn_run(
    client: &Client,
    project: &str,
    child: &str,
    lineage: Option<(&str, &str)>,
) -> Result<ToolContext> {
    let (parent, task) = match lineage {
        Some((parent, task)) => (parent, Some(task)),
        None => {
            let spawner = (SPAWNER, "synthetic-spawner", project, 99);
            insert_session(client, spawner, "synthetic-plain", false).await?;
            (SPAWNER, None)
        }
    };
    let run: String = client
        .query_one(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, status, prompt, task_id)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, 'codex',
                     'running', 'fixture', $4::text::uuid)
             RETURNING id::text",
            &[&MACHINE, &parent, &child, &task],
        )
        .await?
        .get(0);
    let bound = client
        .execute(
            "UPDATE sessions SET agent_run_id = $2::text::uuid, parent_session_id = $3::text::uuid,
                                 agent_depth = 1
             WHERE id = $1::text::uuid",
            &[&child, &run, &parent],
        )
        .await?;
    assert_eq!(bound, 1);
    Ok(ToolContext {
        caller: Some(ToolCaller::Agent {
            session_id: child.to_owned(),
            user_id: None,
            project_id: project.to_owned(),
            agent_run_id: Some(run),
        }),
        ..session_context(child, project)
    })
}

/// A spawned child claims its parent's task, with no `force`, while its run of that task lives.
#[test]
fn claim_task_replays_pythons_answer_to_the_owners_agent_run() -> Result<()> {
    let case = claim_case!(
        "tasks_mcp_authority_lineage_claim",
        "f3354a0b-fd10-5f00-8bf6-fc74377c55e9",
        claim_seed!("tasks_mcp_authority_lineage_claim")
    );
    with_database_url(async |url, client| {
        let (context, _policy) = seed_recorded(&client, &case, None).await?;
        let child = context.session_id.clone().expect("the child's session");
        // The recorder gives an agent-run principal its run; the seed then names the run's
        // parent and task.
        let row = client
            .query_one(
                "SELECT claimed_by_session_id::text, id::text FROM tasks",
                &[],
            )
            .await?;
        let lineage = Some((row.get(0), row.get(1)));
        let context = spawn_run(&client, case.project, &child, lineage).await?;
        let recording = parsed(case.json);
        let answer = answer(
            &claim_registry(&url, None)?,
            "claim_task",
            context,
            recording["invocation"]["arguments"].clone(),
        )
        .await;
        assert_answer(&answer, &recording["response"], case.name);
        let task = recording["response"]["result"]["task_id"]
            .as_str()
            .expect("the recorded task");
        assert_eq!(
            task_owner(&client, task).await?.as_deref(),
            Some(child.as_str())
        );
        // The recorded `worked_on` link is not the tool's: Python's proxy runs the observer
        // `detect_task_claim` (`workflows/observers.py:282-284`) after a spawned agent's call.
        // Natively the gateway runs it (#25976).
        assert_eq!(
            session_task_links(&client).await?,
            [link(task, &child, "claimed")]
        );
        Ok(())
    })
}

#[test]
fn claim_task_replays_pythons_conflict_answer_to_an_agent_run() -> Result<()> {
    let case = claim_case!(
        "tasks_mcp_authority_seat_claims_claim_foreign",
        "843bcfa9-02e7-5bd3-b38a-51b9946c049d",
        claim_seed!("tasks_mcp_authority_seat_claims_claim_foreign")
    );
    replay_refusal(&case, None)
}

/// With no caller at all, and with an operator's key.
#[test]
fn claim_task_replays_pythons_answer_without_a_session() -> Result<()> {
    let case = claim_case!(
        "tasks_mcp_authority_no_session_context_claim",
        "23a6562a-b3a1-5808-9d72-ff9400ff6eb7",
        claim_seed!("tasks_mcp_authority_no_session_context_claim")
    );
    with_database_url(async |url, client| {
        let (context, _policy) = seed_recorded(&client, &case, None).await?;
        let recording = parsed(case.json);
        let before = snapshot(&client).await?;
        let registry = claim_registry(&url, None)?;
        let operator = ToolCaller::ApiKey {
            user_id: "operator".to_owned(),
        };
        for caller in [None, Some(operator)] {
            let context = ToolContext {
                caller,
                ..context.clone()
            };
            let arguments = recording["invocation"]["arguments"].clone();
            let answer = answer(&registry, "claim_task", context, arguments).await;
            assert_answer(&answer, &recording["response"], case.name);
        }
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

macro_rules! sibling {
    ($name:literal, $project:literal) => {
        claim_case!($name, $project, claim_seed!($name))
    };
}

pub(super) fn reopen_ok() -> Case {
    sibling!(
        "tasks_mcp_reopen_task_ok",
        "ca1aa75d-574b-5a36-b032-22f65dde6101"
    )
}

pub(super) fn escalate_ok() -> Case {
    sibling!(
        "tasks_mcp_escalate_task_ok",
        "bd50356f-8eac-5ff2-ae16-f0011319ebc0"
    )
}

pub(super) fn de_escalate_ok() -> Case {
    sibling!(
        "tasks_mcp_de_escalate_task_ok",
        "70a1da05-eece-5450-84c5-22902a006670"
    )
}

pub(super) fn link_ok() -> Case {
    sibling!(
        "tasks_mcp_link_task_to_session_ok",
        "d277d2d3-9fdc-53b0-91c1-eb20e0b16889"
    )
}

pub(super) fn delete_ok() -> Case {
    sibling!(
        "tasks_mcp_delete_task_ok",
        "c9f03b67-8254-555d-a5db-2fc93c3d685b"
    )
}

/// The tasks, session links and lifecycle events, without the times each run stamps.
async fn rows(client: &Client) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT concat_ws(' ', 'task', id, coalesce(claimed_by_session_id::text, '-'),
                              is_escalated, coalesce(escalation_reason, '-'),
                              closed_at IS NULL, coalesce(closed_reason, '-'),
                              coalesce(description, '-')) FROM tasks
             UNION ALL SELECT concat_ws(' ', 'link', task_id, session_id, action)
                       FROM session_tasks
             UNION ALL SELECT concat_ws(' ', 'event', task_id, coalesce(from_state, '-'),
                                        to_state, reason, by_actor) FROM task_lifecycle_events
             ORDER BY 1",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// Python asks only whether a session is calling, so an agent run gets the answer and the row
/// changes recorded for a session.
fn replay_for_an_agent_run(case: &Case) -> Result<()> {
    let recording = parsed(case.json);
    let tool = recording["invocation"]["tool"].as_str().expect("tool");
    let mut changes = Vec::new();
    for spawned in [false, true] {
        with_database_url(async |url, client| {
            let caller = if tool.ends_with("_task_claim") {
                seed_transfer(&client, case, "coordinator", &coordinator()).await?;
                TRANSFER_CALLER
            } else {
                seed_machine(&client).await?;
                replay(&client, case).await?;
                insert_definitions(&client, case.project).await?;
                insert_session(
                    &client,
                    (REOPEN_WRITER, case.name, case.project, 1),
                    "synthetic-plain",
                    false,
                )
                .await?;
                REOPEN_WRITER
            };
            let registry = if tool == "delete_task" {
                delete_registry(&url, &Vacated::new(true))?
            } else {
                let probe = ScriptedProbe::new(CheckoutState::Clean);
                transfer_registry(&url, Some(probe))?.0
            };
            let context = if spawned {
                spawn_run(&client, case.project, caller, None).await?
            } else {
                session_context(caller, case.project)
            };
            let before = rows(&client).await?;
            let arguments = recording["invocation"]["arguments"].clone();
            let answer = answer(&registry, tool, context, arguments).await;
            assert_answer(
                &answer,
                &recorded_transfer_answer(case),
                &format!("{tool}, agent run: {spawned}"),
            );
            let after = rows(&client).await?;
            assert_ne!(after, before, "{tool}");
            changes.push(after);
            Ok(())
        })?;
    }
    assert_eq!(changes.len(), 2, "{tool}: both runs happened");
    assert_eq!(changes[1], changes[0], "{tool}");
    Ok(())
}

#[test]
fn reopen_task_answers_an_agent_run_as_python_does() -> Result<()> {
    replay_for_an_agent_run(&reopen_ok())
}

#[test]
fn escalate_task_answers_an_agent_run_as_python_does() -> Result<()> {
    replay_for_an_agent_run(&escalate_ok())
}

#[test]
fn de_escalate_task_answers_an_agent_run_as_python_does() -> Result<()> {
    replay_for_an_agent_run(&de_escalate_ok())
}

#[test]
fn link_task_to_session_answers_an_agent_run_as_python_does() -> Result<()> {
    replay_for_an_agent_run(&link_ok())
}

#[test]
fn release_task_claim_answers_an_agent_run_as_python_does() -> Result<()> {
    replay_for_an_agent_run(&release_ok())
}

#[test]
fn hand_off_task_claim_answers_an_agent_run_as_python_does() -> Result<()> {
    replay_for_an_agent_run(&hand_off_ok())
}

#[test]
fn delete_task_answers_an_agent_run_as_python_does() -> Result<()> {
    replay_for_an_agent_run(&delete_ok())
}

/// [`snapshot`] with the sessions, for a call refused before it touches any.
pub(super) async fn snapshot_with_sessions(client: &Client) -> Result<Vec<String>> {
    let mut rows = snapshot(client).await?;
    rows.extend(
        client
            .query(
                "SELECT 'session ' || to_jsonb(s)::text FROM sessions s ORDER BY 1",
                &[],
            )
            .await?
            .iter()
            .map(|row| row.get::<_, String>(0)),
    );
    Ok(rows)
}

/// The dispatcher names the session and project the run's credential proves, or the call is
/// refused before any read, session activity or write. Every tool is called with each mismatch
/// before an answer is compared, so a wrong answer hides no write.
#[test]
fn an_agent_run_dispatched_as_another_session_is_refused() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let verified = spawn_run(&client, PROJECT, CALLER, Some((OWNER, TASK))).await?;
        // Not active, so that marking either session active would show.
        client
            .execute("UPDATE sessions SET status = 'paused'", &[])
            .await?;
        let before = snapshot_with_sessions(&client).await?;
        let activity = Activity::new(&url, true)?;
        let claims = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            Some(Arc::clone(&activity) as _),
        ))?;
        let deletes = delete_registry(&url, &Vacated::new(true))?;
        let claim = ("claim_task".to_owned(), json!({"task_id": TASK}));
        let siblings = [
            reopen_ok(),
            escalate_ok(),
            de_escalate_ok(),
            link_ok(),
            release_ok(),
            hand_off_ok(),
            delete_ok(),
        ]
        .map(|case| {
            let invocation = parsed(case.json)["invocation"].clone();
            let tool = invocation["tool"].as_str().expect("tool").to_owned();
            let mut arguments = invocation["arguments"].clone();
            // A task that exists whichever project is dispatched.
            arguments["task_id"] = json!(TASK);
            (tool, arguments)
        });
        let other_session = ToolContext {
            session_id: Some(OWNER.to_owned()),
            ..verified.clone()
        };
        let other_project = ToolContext {
            project_id: Some(RECORDED_PEER.to_owned()),
            ..verified
        };
        let mut touched = Vec::new();
        let mut answers = Vec::new();
        let mut refusals = Vec::new();
        for (tool, arguments) in std::iter::once(claim).chain(siblings) {
            let registry = if tool == "delete_task" {
                &deletes
            } else {
                &claims
            };
            for (mismatch, context) in [
                ("another session", &other_session),
                ("another project", &other_project),
            ] {
                let case = format!("{tool}, {mismatch}");
                let answer = answer(registry, &tool, context.clone(), arguments.clone()).await;
                let asked = activity.take_asked();
                if !asked.is_empty() {
                    touched.push(format!("{case}: activity of {asked:?}"));
                }
                if snapshot_with_sessions(&client).await? != before {
                    touched.push(format!("{case}: rows changed, here or in an earlier call"));
                }
                answers.push((case.clone(), answer));
                refusals.push((
                    case,
                    json!({"raised": format!(
                        "EXECUTION_ERROR: {tool} requires the verified session and project"
                    )}),
                ));
            }
        }
        assert_eq!(touched, Vec::<String>::new());
        assert_eq!(answers.len(), 16);
        assert_eq!(answers, refusals);
        Ok(())
    })
}
