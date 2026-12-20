//! `update_task` in the dormant update candidate (RED 3653).
//!
//! Python's eleven recorded calls replay through a fixture built from each recording's seed:
//! its projects, the protection policy its project declares in a checkout, its principals'
//! sessions with their `_agent_type`, and one synthetic definition per agent name. The other
//! cases follow `tasks/_crud.py:494-702` and `storage/tasks/_updates.py:75-286`. Label writes
//! are covered with `add_label` and `remove_label` in `labels.rs` (RED 4197).

use std::fs;
use std::path::PathBuf;

use gobby_core::mcp::ToolError;
use gobby_tasks::mcp::update_candidate_fragment;

use super::*;

macro_rules! update_json {
    ($name:literal) => {
        include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json"))
    };
}

macro_rules! update_case {
    ($name:literal, $project:literal) => {
        Case {
            name: $name,
            project: $project,
            json: update_json!($name),
            sql: include_str!(concat!(
                "../../../../tests/contracts/v3/seeds/",
                $name,
                ".sql"
            )),
        }
    };
}

/// The holder every policy recording seeds with a fixed id; the spawned refusal names it.
const UPDATE_HOLDER: &str = "badb532f-6283-50ed-aa5e-4b3ddb74fc63";
/// The session id given to each other recorded principal, by label.
const UPDATE_PRINCIPALS: [(&str, &str); 14] = [
    ("writer", "d9000000-0000-4000-8000-000000000001"),
    ("plain", "d9000000-0000-4000-8000-000000000002"),
    ("visitor", "d9000000-0000-4000-8000-000000000003"),
    ("guarded", "d9000000-0000-4000-8000-000000000004"),
    ("caller", "d9000000-0000-4000-8000-000000000005"),
    ("owner", "d9000000-0000-4000-8000-000000000006"),
    ("spawned", "d9000000-0000-4000-8000-000000000007"),
    ("bystander", "d9000000-0000-4000-8000-000000000008"),
    ("remover", "d9000000-0000-4000-8000-000000000009"),
    ("seat", "d9000000-0000-4000-8000-00000000000a"),
    ("filer", "d9000000-0000-4000-8000-00000000000b"),
    ("receiver", "d9000000-0000-4000-8000-00000000000c"),
    ("claimer", "d9000000-0000-4000-8000-00000000000d"),
    ("child", "d9000000-0000-4000-8000-00000000000e"),
];
const UPDATE_ROOT: &str = "d9000000-0000-4000-8000-000000000011";
const UPDATE_MOVED: &str = "d9000000-0000-4000-8000-000000000012";
const UPDATE_PARENT: &str = "d9000000-0000-4000-8000-000000000013";
const UPDATE_CHILD: &str = "d9000000-0000-4000-8000-000000000014";
const UPDATE_OTHER_PROJECT: &str = "d9000000-0000-4000-8000-000000000015";
const UPDATE_OTHER_TASK: &str = "d9000000-0000-4000-8000-000000000016";
const UPDATE_SECOND_CALLER: &str = "d9000000-0000-4000-8000-000000000017";
const UPDATE_MISSING: &str = "d9000000-0000-4000-8000-0000000000ff";

/// The synthetic definitions the recordings name: one honours the project's task protections,
/// the other opts out.
const SYNTHETIC_DEFINITIONS: [(&str, bool); 2] =
    [("synthetic-protected", true), ("synthetic-plain", false)];

/// The synthetic definition the label recordings name for a seat that may remove the
/// security-review label, and the one capability it holds.
pub(super) const LABEL_REMOVER: (&str, &str) =
    ("synthetic-label-remover", "remove_security_review_label");

pub(super) fn update_registry(url: &str, evaluator: &Arc<Vacated>) -> Result<ToolRegistry> {
    let evaluator: Arc<dyn ClosureEvaluator> = Arc::clone(evaluator) as _;
    Ok(registry(vec![update_candidate_fragment(
        pool(url)?,
        MACHINE.parse()?,
        evaluator,
    )])?)
}

/// [`update_registry`] over a pool armed with the write fence, as the daemon's pool is: the
/// vacated-parent close runs in a fenced transaction, which an unarmed pool refuses.
pub(super) async fn armed_update_registry(
    client: &Client,
    url: &str,
    evaluator: &Arc<Vacated>,
) -> Result<ToolRegistry> {
    const TOKEN: &str = "tasks-mcp-update-test";
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&TOKEN],
        )
        .await?;
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-gtasks-mcp-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(TOKEN, 1));
    let evaluator: Arc<dyn ClosureEvaluator> = Arc::clone(evaluator) as _;
    Ok(registry(vec![update_candidate_fragment(
        Arc::new(pool),
        MACHINE.parse()?,
        evaluator,
    )])?)
}

/// A temporary checkout of one project on [`MACHINE`] whose `.gobby/project.json` holds
/// `metadata`, removed on drop.
pub(super) struct PolicyCheckout(PathBuf);

impl PolicyCheckout {
    async fn create(client: &Client, project: &str, metadata: &Value) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-task-update-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join(".gobby"))?;
        let checkout = Self(root);
        fs::write(checkout.0.join(".gobby/project.json"), metadata.to_string())?;
        let root_path = checkout.0.to_str().expect("utf-8 temp dir").to_owned();
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &project, &root_path],
            )
            .await?;
        Ok(checkout)
    }
}

impl Drop for PolicyCheckout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) async fn insert_definitions(client: &Client, project: &str) -> Result<()> {
    let (remover, capability) = LABEL_REMOVER;
    let definitions = SYNTHETIC_DEFINITIONS
        .into_iter()
        .map(|(name, respects)| {
            let definition = json!({
                "prompts": {"agent": "Synthetic."},
                "respect_task_protections": respects,
                "workflows": {"rule_selectors": {}},
            });
            (name, definition)
        })
        .chain(std::iter::once((
            remover,
            json!({
                "prompts": {"agent": "Synthetic."},
                "capabilities": [capability],
                "workflows": {"rule_selectors": {}},
            }),
        )));
    for (name, definition) in definitions {
        client
            .execute(
                "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, true)",
                &[&project, &name, &definition],
            )
            .await?;
    }
    Ok(())
}

pub(super) async fn insert_session(
    client: &Client,
    (id, external, project, seq): (&str, &str, &str, i32),
    agent: &str,
    spawned: bool,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num,
                                   agent_depth)
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'codex', $4::text::uuid, 'active', $5, $6)",
            &[&id, &external, &MACHINE, &project, &seq, &i32::from(spawned)],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&id, &json!({"_agent_type": agent})],
        )
        .await?;
    Ok(())
}

/// Seed one recorded case as its recording's seed describes, and answer the call context its
/// credential names: `operator` calls with no session, `session:<label>` as that principal's
/// session, `agent_run:<label>` as that spawned principal's agent bearer.
pub(super) async fn seed_recorded(
    client: &Client,
    case: &Case,
    peer: Option<&str>,
) -> Result<(ToolContext, Option<PolicyCheckout>)> {
    seed_machine(client).await?;
    let recording = parsed(case.json);
    let mut checkout = None;
    let mut principals: Vec<(String, String, String)> = Vec::new();
    for step in recording["seed"].as_array().expect("recorded seed") {
        if let Some(project) = step.get("project") {
            let (id, name) = match project["as"].as_str() {
                Some("peer") => (
                    peer.expect("recorded peer project"),
                    format!("{}/peer", case.name),
                ),
                _ => (case.project, case.name.to_owned()),
            };
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                    &[&id, &name],
                )
                .await?;
            insert_definitions(client, id).await?;
            if let Some(policy) = project.get("policy") {
                let metadata = json!({"task_protection_policy": policy});
                checkout = Some(PolicyCheckout::create(client, id, &metadata).await?);
            }
        } else if let Some(principal) = step.get("principal") {
            let label = principal["label"].as_str().expect("principal label");
            let id = if principal["fixed_session"] == true {
                UPDATE_HOLDER
            } else {
                UPDATE_PRINCIPALS
                    .iter()
                    .find(|(known, _)| *known == label)
                    .map(|(_, id)| *id)
                    .expect("a session id for the recorded principal")
            };
            let project = match principal["project"].as_str() {
                Some("peer") => peer.expect("recorded peer project"),
                _ => case.project,
            };
            let seq = i32::try_from(principals.len())? + 1;
            insert_session(
                client,
                (id, &format!("{}/{label}", case.name), project, seq),
                principal["agent"].as_str().expect("principal agent"),
                principal["kind"] == "agent_run",
            )
            .await?;
            principals.push((label.to_owned(), id.to_owned(), project.to_owned()));
        }
    }
    client.batch_execute(case.sql).await?;
    let credential = recording["credential"].as_str().expect("credential");
    let principal = |label: &str| {
        principals
            .iter()
            .find(|(known, _, _)| known == label)
            .cloned()
            .expect("the credential's principal")
    };
    let context = match credential.split_once(':') {
        None => ToolContext {
            project_id: Some(case.project.to_owned()),
            machine_id: Some(MACHINE.to_owned()),
            ..ToolContext::default()
        },
        Some(("session", label)) => {
            let (_, session, project) = principal(label);
            session_context(&session, &project)
        }
        Some(("agent_run", label)) => {
            let (_, session, project) = principal(label);
            ToolContext {
                session_id: Some(session.clone()),
                project_id: Some(project.clone()),
                machine_id: Some(MACHINE.to_owned()),
                caller: Some(ToolCaller::Agent {
                    session_id: session,
                    user_id: None,
                    project_id: project,
                    agent_run_id: None,
                }),
                ..Default::default()
            }
        }
        Some(_) => panic!("unknown credential {credential}"),
    };
    Ok((context, checkout))
}

/// Every stored task as (id, title), by id.
async fn titles(client: &Client) -> Result<Vec<(String, String)>> {
    Ok(client
        .query("SELECT id::text, title FROM tasks ORDER BY id", &[])
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// `before` with the recording's `tasks` title changes applied.
fn with_recorded_changes(before: &[(String, String)], recording: &Value) -> Vec<(String, String)> {
    let mut expected = before.to_vec();
    let changed = recording["db_delta"][0]["recorded"]["changed"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for change in changed {
        assert_eq!(change["column"], "title", "only title changes are recorded");
        let id = change["key"]["id"].as_str().expect("changed id");
        let row = expected
            .iter_mut()
            .find(|(known, _)| known == id)
            .expect("the changed task is seeded");
        row.1 = change["after"].as_str().expect("new title").to_owned();
    }
    expected
}

fn replay_update(case: Case, peer: Option<&'static str>) -> Result<()> {
    with_database_url(async |url, client| {
        let (context, _checkout) = seed_recorded(&client, &case, peer).await?;
        let before = titles(&client).await?;
        let evaluator = Vacated::new(true);
        call(&update_registry(&url, &evaluator)?, &case, context).await?;
        assert_eq!(
            titles(&client).await?,
            with_recorded_changes(&before, &parsed(case.json)),
            "{}",
            case.name
        );
        assert_eq!(evaluator.evaluated(), [], "{}", case.name);
        Ok(())
    })
}

#[test]
fn update_candidate_descriptor_matches_python_listing() -> Result<()> {
    let registry = update_registry("postgresql://test@127.0.0.1:1/test", &Vacated::new(true))?;
    // RED 4197: the label tools join the update candidate; labels.rs checks their descriptors.
    let mut listed_names = names(&registry, TASKS);
    listed_names.sort_unstable();
    assert_eq!(listed_names, ["add_label", "remove_label", "update_task"]);
    let registered = registry.tool(TASKS, "update_task").expect("update_task");
    let schema = structured(update_json!("tasks_mcp_schema_update_task"))["tool"].clone();
    let listed = recorded_listing(TASKS)
        .into_iter()
        .find(|entry| entry["name"] == "update_task")
        .expect("update_task in recording");
    assert_eq!(registered.description(), schema["description"]);
    // Declared difference: the native schema names no bundled agent definition (AGENTS.md
    // rule 16), so these two property descriptions are reworded generically; all else matches.
    let mut expected = schema["inputSchema"].clone();
    for property in ["assigned_agent", "implementation_domain"] {
        let pointer = format!("/properties/{property}/description");
        let native = registered.input_schema().pointer(&pointer).cloned();
        let recorded = expected
            .pointer_mut(&pointer)
            .expect("recorded description");
        assert_ne!(Some(&*recorded), native.as_ref(), "{property}");
        *recorded = native.expect("native description");
    }
    assert_eq!(registered.input_schema(), &expected);
    assert_eq!(
        registered.brief().map(Value::from),
        Some(listed["brief"].clone())
    );
    assert!(!registered.read_only());
    Ok(())
}

/// Python's plain recorded calls. A UUID names a task in any project (ruling 50): a session of
/// the case project retitles the peer project's task, and a visitor from the peer project
/// retitles the case project's task.
#[test]
fn update_task_replays_pythons_recorded_calls() -> Result<()> {
    replay_update(
        update_case!(
            "tasks_mcp_update_task_ok",
            "75a8c869-4f16-53ca-be7e-14c6847d4824"
        ),
        None,
    )?;
    replay_update(
        Case {
            name: "tasks_mcp_update_task_not_found",
            project: "fed68176-deae-5014-b3aa-5d12cfebbaa7",
            json: update_json!("tasks_mcp_update_task_not_found"),
            sql: "",
        },
        None,
    )?;
    replay_update(
        update_case!(
            "tasks_mcp_authority_foreign_project_update",
            "57621272-c686-52f9-a931-71c8761de709"
        ),
        Some("a0e1dfa1-33af-5b85-8a5f-565e9e710131"),
    )?;
    replay_update(
        update_case!(
            "tasks_mcp_authority_foreign_session_update",
            "b2cff971-0a8f-5ae8-b696-5180af5dcca0"
        ),
        Some("a4928c83-aea7-5072-866e-ead9a19546c5"),
    )
}

/// The caller definition's mutation policy (`_authorization.py:132-155`): no session, the
/// operator's unspawned terminal, the claim's holder and an opted-out definition each update;
/// a spawned seat bound by protections is refused another session's claim, and a protected
/// seat a protected subtree root. A refusal changes nothing.
#[test]
fn update_task_replays_the_recorded_mutation_policy() -> Result<()> {
    for case in [
        update_case!(
            "tasks_mcp_update_context_absent",
            "45f4004f-be59-5c47-a8e5-0afa56b3d292"
        ),
        update_case!(
            "tasks_mcp_update_context_default",
            "3bd136ba-fff1-52e5-84b9-babb0e702984"
        ),
        update_case!(
            "tasks_mcp_update_context_holder",
            "1a4871e6-89db-5955-a744-f2eb9886c3b9"
        ),
        update_case!(
            "tasks_mcp_update_context_opted_out",
            "6a4a71de-5583-5cca-aad6-c2c6dc74b404"
        ),
        update_case!(
            "tasks_mcp_update_context_spawned",
            "9c51aa15-51d5-5b2b-a44a-9ef94e589895"
        ),
        update_case!(
            "tasks_mcp_authority_protected_update",
            "92d99b40-b973-5cc1-88b5-c5b965c2d3b5"
        ),
    ] {
        replay_update(case, None)?;
    }
    Ok(())
}

async fn insert_update_task(
    client: &Client,
    (id, project, seq): (&str, &str, i32),
    parent: Option<(&str, &str)>,
) -> Result<()> {
    let path = parent.map_or_else(|| seq.to_string(), |(_, path)| format!("{path}.{seq}"));
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, parent_task_id, path_cache)
             VALUES ($1::text::uuid, $2::text::uuid, 'update fixture', $3, $4::text::uuid, $5)",
            &[&id, &project, &seq, &parent.map(|(id, _)| id), &path],
        )
        .await?;
    Ok(())
}

async fn parent_of(client: &Client, task: &str) -> Result<Option<String>> {
    Ok(client
        .query_one(
            "SELECT parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

/// The guarded-links project with a protected seat, the subtree root `#3` and the unprotected
/// root `#4`, under a policy naming `#3`.
async fn seed_protected_parent(client: &Client) -> Result<PolicyCheckout> {
    seed_guarded_links(client).await?;
    insert_definitions(client, LINK_PROJECT).await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&LINK_CALLER, &json!({"_agent_type": "synthetic-protected"})],
        )
        .await?;
    insert_update_task(client, (UPDATE_ROOT, LINK_PROJECT, 3), None).await?;
    insert_update_task(client, (UPDATE_MOVED, LINK_PROJECT, 4), None).await?;
    PolicyCheckout::create(
        client,
        LINK_PROJECT,
        &json!({"task_protection_policy": {"subtree_roots": ["#3"]}}),
    )
    .await
}

/// Python applies the policy to the proposed parent too (`_crud.py:551-557`): a protected seat
/// may not move an unprotected task under a protected subtree root, and the task stays put.
#[test]
fn update_task_applies_the_policy_to_the_new_parent() -> Result<()> {
    with_database_url(async |url, client| {
        let _checkout = seed_protected_parent(&client).await?;
        let registry = update_registry(&url, &Vacated::new(true))?;
        assert_eq!(
            registry
                .call(
                    TASKS,
                    "update_task",
                    session_context(LINK_CALLER, LINK_PROJECT),
                    json!({"task_id": "#4", "parent_task_id": "#3"}),
                )
                .await?,
            json!({"error": "Task mutation refused: task #3 is a protected subtree root."})
        );
        assert_eq!(parent_of(&client, UPDATE_MOVED).await?, None);
        assert_eq!(
            registry
                .call(
                    TASKS,
                    "update_task",
                    session_context(LINK_CALLER, LINK_PROJECT),
                    json!({"task_id": "#4", "title": "Retitled outside the subtree"}),
                )
                .await?,
            json!({})
        );
        Ok(())
    })
}

/// Python raises when it cannot read the caller's definition. Native raises a fixed text, never
/// the storage error's.
#[test]
fn update_task_raises_a_fixed_text_when_the_definition_cannot_be_read() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        client
            .batch_execute("ALTER TABLE session_variables RENAME TO session_variables_away")
            .await?;
        let before = titles(&client).await?;
        let raised = update_registry(&url, &Vacated::new(true))?
            .call(
                TASKS,
                "update_task",
                session_context(LINK_OWNER, LINK_PROJECT),
                json!({"task_id": "#1", "title": "Synthetic new title"}),
            )
            .await;
        assert!(
            matches!(
                &raised,
                Err(ToolError::Failed { code, message })
                    if code == "EXECUTION_ERROR"
                        && message == "The caller's definition could not be read"
            ),
            "{raised:?}"
        );
        assert_eq!(titles(&client).await?, before);
        Ok(())
    })
}

/// `escalation_reason` rewrites the reason of an escalated task only, keeping its escalation
/// time (`_crud.py:528-531`).
#[test]
fn update_task_rewrites_escalation_reason_only_on_an_escalated_task() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        let registry = update_registry(&url, &Vacated::new(true))?;
        let update = |task: &'static str| {
            registry.call(
                TASKS,
                "update_task",
                session_context(LINK_OWNER, LINK_PROJECT),
                json!({"task_id": task, "escalation_reason": "Synthetic new reason"}),
            )
        };
        assert_eq!(
            update("#1").await?,
            json!({"error": "Cannot update escalation_reason for a task that is not escalated."})
        );
        client
            .execute(
                "UPDATE tasks SET escalated_at = '2026-01-01T00:00:00Z', is_escalated = TRUE,
                                  escalation_reason = 'Synthetic old reason'
                 WHERE id = $1::text::uuid",
                &[&LINK_OTHER_TASK],
            )
            .await?;
        assert_eq!(update("#2").await?, json!({}));
        let row = client
            .query_one(
                "SELECT escalation_reason, escalated_at = '2026-01-01T00:00:00Z', is_escalated
                 FROM tasks WHERE id = $1::text::uuid",
                &[&LINK_OTHER_TASK],
            )
            .await?;
        let state: (Option<String>, bool, bool) = (row.get(0), row.get(1), row.get(2));
        assert_eq!(state, (Some("Synthetic new reason".to_owned()), true, true));
        let reason: Option<String> = client
            .query_one(
                "SELECT escalation_reason FROM tasks WHERE id = $1::text::uuid",
                &[&LINK_TASK],
            )
            .await?
            .get(0);
        assert_eq!(reason, None);
        Ok(())
    })
}

/// Every plain field the tool takes is written in one call: validation criteria stripped, the
/// declared file scope replaced (`_updates.py:75-286`, `_update_facade.py:26-137`), and an
/// empty `parent_task_id` clears the parent (`_crud.py:544-559`). The cleared parent is
/// vacated, so its close walk needs the armed pool.
#[test]
fn update_task_writes_every_plain_field() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        insert_update_task(&client, (UPDATE_PARENT, LINK_PROJECT, 3), None).await?;
        insert_update_task(
            &client,
            (UPDATE_CHILD, LINK_PROJECT, 4),
            Some((UPDATE_PARENT, "3")),
        )
        .await?;
        client
            .execute(
                "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                 VALUES ($1::text::uuid, 'docs/synthetic/old.md', 'manual')",
                &[&UPDATE_CHILD],
            )
            .await?;
        // The new affected file is a declared target; the checkout lacks it.
        let _checkout = PolicyCheckout::create(&client, LINK_PROJECT, &json!({})).await?;
        let registry = armed_update_registry(&client, &url, &Vacated::new(true)).await?;
        assert_eq!(
            registry
                .call(
                    TASKS,
                    "update_task",
                    session_context(LINK_CALLER, LINK_PROJECT),
                    json!({
                        "task_id": "#4",
                        "title": "Synthetic full update",
                        "description": "Synthetic described",
                        "priority": 1,
                        "validation_criteria": "  Synthetic criteria.  ",
                        "parent_task_id": "",
                        "category": "docs",
                        "task_type": "bug",
                        "start_date": "2026-03-01",
                        "due_date": "2026-03-15",
                        "assigned_agent": "synthetic-agent",
                        "implementation_domain": "backend",
                        "additional_skills": ["synthetic-skill"],
                        "affected_files": ["docs/synthetic/new.md"],
                    }),
                )
                .await?,
            json!({"targets_not_found": ["docs/synthetic/new.md"]})
        );
        let row = client
            .query_one(
                "SELECT jsonb_build_object(
                    'title', title, 'description', description, 'priority', priority,
                    'validation_criteria', validation_criteria,
                    'parent_task_id', parent_task_id, 'path_cache', path_cache,
                    'category', category, 'task_type', task_type,
                    'start_date', start_date::text, 'due_date', due_date::text,
                    'assigned_agent', assigned_agent,
                    'implementation_domain', implementation_domain,
                    'additional_skills', additional_skills)
                 FROM tasks WHERE id = $1::text::uuid",
                &[&UPDATE_CHILD],
            )
            .await?;
        let stored: Value = row.get(0);
        assert_eq!(
            stored,
            json!({
                "title": "Synthetic full update",
                "description": "Synthetic described",
                "priority": 1,
                "validation_criteria": "Synthetic criteria.",
                "parent_task_id": null,
                "path_cache": "4",
                "category": "docs",
                "task_type": "bug",
                "start_date": "2026-03-01",
                "due_date": "2026-03-15",
                "assigned_agent": "synthetic-agent",
                "implementation_domain": "backend",
                "additional_skills": ["synthetic-skill"],
            })
        );
        let files: Vec<String> = client
            .query(
                "SELECT file_path FROM task_affected_files WHERE task_id = $1::text::uuid
                 ORDER BY file_path",
                &[&UPDATE_CHILD],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(files, ["docs/synthetic/new.md"]);
        Ok(())
    })
}

/// A `#N` task or parent resolves in the dispatched project, with Python's resolver texts; a
/// UUID names its task in any project (ruling 50), and an unknown one is not found.
#[test]
fn update_task_resolves_task_and_parent_references() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'other')",
                &[&UPDATE_OTHER_PROJECT],
            )
            .await?;
        insert_update_task(&client, (UPDATE_OTHER_TASK, UPDATE_OTHER_PROJECT, 1), None).await?;
        let registry = update_registry(&url, &Vacated::new(true))?;
        let update = |arguments: Value| {
            registry.call(
                TASKS,
                "update_task",
                session_context(LINK_CALLER, LINK_PROJECT),
                arguments,
            )
        };
        let before = titles(&client).await?;
        for (arguments, error) in [
            (
                json!({"task_id": "#99", "title": "Unused"}),
                "Task #99 not found in project".to_owned(),
            ),
            (
                json!({"task_id": UPDATE_MISSING, "title": "Unused"}),
                format!("Task {UPDATE_MISSING} not found"),
            ),
            (
                json!({"task_id": "other#1", "title": "Unused"}),
                "Task reference 'other#1' does not match scoped project 'guarded-links'".to_owned(),
            ),
            (
                json!({"task_id": "#1", "title": "Unused", "parent_task_id": "#99"}),
                "Invalid parent_task_id '#99': Task #99 not found in project".to_owned(),
            ),
        ] {
            assert_eq!(
                update(arguments.clone()).await?,
                json!({"error": error}),
                "{arguments}"
            );
        }
        assert_eq!(titles(&client).await?, before);
        assert_eq!(
            update(json!({"task_id": UPDATE_OTHER_TASK, "title": "Retitled across projects"}))
                .await?,
            json!({})
        );
        let title: String = client
            .query_one(
                "SELECT title FROM tasks WHERE id = $1::text::uuid",
                &[&UPDATE_OTHER_TASK],
            )
            .await?
            .get(0);
        assert_eq!(title, "Retitled across projects");
        Ok(())
    })
}

/// Moving a parent's last open child out evaluates the vacated parent after the update commits
/// (`_update_facade.py:104-112`): an allowed close closes it, a denied one leaves it open, and
/// the update answers either way.
#[test]
fn update_task_closes_the_vacated_parent_through_the_evaluator() -> Result<()> {
    for allow in [true, false] {
        with_database_url(async |url, client| {
            seed_guarded_links(&client).await?;
            insert_update_task(&client, (UPDATE_PARENT, LINK_PROJECT, 3), None).await?;
            insert_update_task(
                &client,
                (UPDATE_CHILD, LINK_PROJECT, 4),
                Some((UPDATE_PARENT, "3")),
            )
            .await?;
            insert_update_task(&client, (UPDATE_ROOT, LINK_PROJECT, 5), None).await?;
            let evaluator = Vacated::new(allow);
            let registry = armed_update_registry(&client, &url, &evaluator).await?;
            assert_eq!(
                registry
                    .call(
                        TASKS,
                        "update_task",
                        session_context(LINK_CALLER, LINK_PROJECT),
                        json!({"task_id": "#4", "parent_task_id": "#5"}),
                    )
                    .await?,
                json!({}),
                "allow {allow}"
            );
            assert_eq!(
                evaluator.evaluated(),
                [(UPDATE_PARENT.to_owned(), "ancestor".to_owned())],
                "allow {allow}"
            );
            assert_eq!(
                parent_of(&client, UPDATE_CHILD).await?.as_deref(),
                Some(UPDATE_ROOT)
            );
            let expected = if allow {
                (true, Some("done".to_owned()), None)
            } else {
                (false, None, None)
            };
            assert_eq!(
                closed_state(&client, UPDATE_PARENT).await?,
                expected,
                "allow {allow}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// Two sessions moving two root tasks under each other at once: both wait on the gate, then
/// exactly one move commits and the other answers Python's descendant refusal, with no cycle,
/// no deadlock and no unbounded wait.
#[test]
fn inverse_moves_commit_one_and_refuse_the_other() -> Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- bounded poll for both moves to wait on a PostgreSQL row lock
    with_database_url(async |url, mut client| {
        seed_guarded_links(&client).await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active', 3)",
                &[&UPDATE_SECOND_CALLER, &MACHINE, &LINK_PROJECT],
            )
            .await?;
        insert_update_task(&client, (UPDATE_PARENT, LINK_PROJECT, 3), None).await?;
        insert_update_task(&client, (UPDATE_CHILD, LINK_PROJECT, 4), None).await?;
        let registry = update_registry(&url, &Vacated::new(true))?;
        let mv = |caller: &'static str, task: &'static str, parent: &'static str| {
            registry.call(
                TASKS,
                "update_task",
                session_context(caller, LINK_PROJECT),
                json!({"task_id": task, "parent_task_id": parent}),
            )
        };

        let gate = client.transaction().await?;
        gate.execute(
            "SELECT 1 FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid) FOR UPDATE",
            &[&UPDATE_PARENT, &UPDATE_CHILD],
        )
        .await?;
        let release = async move {
            let mut waiting: i64 = 0;
            for _ in 0..100 {
                gate.batch_execute("SELECT pg_stat_clear_snapshot()")
                    .await?;
                waiting = gate
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database()
                           AND application_name = 'gobby-gdaemon-gtasks-mcp-test'
                           AND wait_event_type = 'Lock'",
                        &[],
                    )
                    .await?
                    .get(0);
                if waiting == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            gate.commit().await?;
            anyhow::Ok(waiting)
        };
        let (waiting, first, second) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                release,
                mv(LINK_CALLER, "#3", "#4"),
                mv(UPDATE_SECOND_CALLER, "#4", "#3"),
            )
        })
        .await?;
        assert_eq!(waiting?, 2);
        let mut answers = [first?, second?];
        answers.sort_by_key(Value::to_string);
        assert_eq!(
            answers,
            [
                json!({"error": "Cannot set a task parent to one of its descendants"}),
                json!({}),
            ]
        );
        let parents = [
            parent_of(&client, UPDATE_PARENT).await?,
            parent_of(&client, UPDATE_CHILD).await?,
        ];
        assert_eq!(
            parents.iter().filter(|parent| parent.is_some()).count(),
            1,
            "{parents:?}"
        );
        Ok(())
    })
}
