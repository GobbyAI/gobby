//! `create_task` in the dormant create candidate (RED 4314, #26636; its claim RED 4385, #26666).
//!
//! Python's recorded calls replay through the recorded fixture of `update.rs`. The other cases
//! follow `create_task` (`mcp_proxy/tools/tasks/_crud.py:65-332`) and
//! `storage/tasks/_creation.py`: the session resolves, then the project, the label rule, the
//! parent and the declared targets, and only then is the task written. A refusal writes nothing.
//!
//! Coordinator rulings b7bc9344 and 32194f9f set where native differs: the whole create, its
//! claim included, is one transaction, so a step Python lets raise leaves no task. Only the
//! session's activity commits before it, through the writer injected for a claim, and the
//! claimed-task skill variables stay the hook observer's to write. The `created` link stays best
//! effort.

use std::convert::Infallible;
use std::fs;
use std::path::PathBuf;

use anyhow::Context as _;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_tasks::mcp::create_candidate_fragment;
use serde_json::Map;
use tokio::sync::watch;

use super::claim::{Activity, seed_variables, stale_skill_variables, status_of, variables_of};
use super::update::seed_recorded;
use super::*;

macro_rules! create_case {
    ($name:literal, $project:literal, $sql:expr) => {
        Case {
            name: $name,
            project: $project,
            json: include_str!(concat!("../../../../tests/contracts/v3/", $name, ".json")),
            sql: $sql,
        }
    };
}

const PROJECT: &str = "d9200000-0000-4000-8000-000000000001";
/// Another project, named [`PEER_NAME`].
const PEER: &str = "d9200000-0000-4000-8000-000000000002";
const PEER_NAME: &str = "create peer";
/// Sessions of [`PROJECT`]: an unspawned terminal (`#1`), a headless one (`#2`) and a spawned
/// one (`#3`).
const CALLER: &str = "d9200000-0000-4000-8000-000000000011";
const HEADLESS: &str = "d9200000-0000-4000-8000-000000000012";
const SPAWNED: &str = "d9200000-0000-4000-8000-000000000013";
/// A session id no session row carries, and a task id no task row carries.
const UNKNOWN_SESSION: &str = "d9200000-0000-4000-8000-0000000000fe";
const MISSING_TASK: &str = "d9200000-0000-4000-8000-0000000000ff";
/// Tasks of [`PROJECT`]: open (`#1`) and closed (`#2`); and the open `#1` of [`PEER`].
const OPEN_TASK: &str = "d9200000-0000-4000-8000-000000000021";
const CLOSED_TASK: &str = "d9200000-0000-4000-8000-000000000022";
const PEER_TASK: &str = "d9200000-0000-4000-8000-000000000023";

const FOREIGN_CLAIM: &str = "claim=true ignored: cannot claim a task in a different project";
const INACTIVE_CLAIM: &str = "claim=true ignored: current session could not be marked active";

/// A temporary checkout, removed on drop.
struct Checkout(PathBuf);

impl Checkout {
    /// An empty directory registered as the checkout of `project` on [`MACHINE`].
    async fn register(client: &Client, project: &str) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-task-create-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let checkout = Self(root);
        let path = checkout.0.to_str().expect("utf-8 temp dir").to_owned();
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &project, &path],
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

async fn seed(client: &Client) -> Result<()> {
    seed_machine(client).await?;
    for (id, name) in [(PROJECT, "create"), (PEER, PEER_NAME)] {
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&id, &name],
            )
            .await?;
    }
    for (id, seq, kind, depth) in [
        (CALLER, 1, "terminal", 0),
        (HEADLESS, 2, "headless", 0),
        (SPAWNED, 3, "terminal", 1),
    ] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                       seq_num, session_type, agent_depth)
                 VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active',
                         $4, $5, $6)",
                &[&id, &MACHINE, &PROJECT, &seq, &kind, &depth],
            )
            .await?;
    }
    for (id, project, seq, path, closed) in [
        (OPEN_TASK, PROJECT, 1, "1", false),
        (CLOSED_TASK, PROJECT, 2, "2", true),
        (PEER_TASK, PEER, 1, "1", false),
    ] {
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, closed_at,
                                    closed_reason)
                 VALUES ($1::text::uuid, $2::text::uuid, 'create fixture', $3, $4,
                         CASE WHEN $5 THEN now() END, CASE WHEN $5 THEN 'done' END)",
                &[&id, &project, &seq, &path, &closed],
            )
            .await?;
    }
    Ok(())
}

const SHOW_RESULT: &str = "gobby-tasks.show_result_on_create";

/// The create candidate over the configuration epoch `config`.
fn create_registry(url: &str, config: watch::Receiver<ConfigEpoch>) -> Result<ToolRegistry> {
    Ok(registry(vec![create_candidate_fragment(
        pool(url)?,
        MACHINE.parse()?,
        config,
        None,
        None,
    )])?)
}

/// An epoch whose active values hold only `gobby-tasks.show_result_on_create`.
fn epoch(show: bool) -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([(SHOW_RESULT.to_owned(), json!(show))])),
    }
}

/// A configuration receiver holding `show`, or the unpublished epoch.
fn configured(show: Option<bool>) -> watch::Receiver<ConfigEpoch> {
    config_channel(show.map_or_else(ConfigEpoch::unpublished, epoch)).1
}

/// [`create_registry`] with the writer through which `claim=true` confirms the session's activity.
fn claiming_registry(url: &str, activity: Option<Arc<Activity>>) -> Result<ToolRegistry> {
    Ok(registry(vec![create_candidate_fragment(
        pool(url)?,
        MACHINE.parse()?,
        configured(None),
        activity.map(|activity| activity as _),
        None,
    )])?)
}

async fn pause(client: &Client, session: &str) -> Result<()> {
    client
        .execute(
            "UPDATE sessions SET status = 'paused' WHERE id = $1::text::uuid",
            &[&session],
        )
        .await?;
    Ok(())
}

/// Call `create_task` and answer as the REST transport does; an error the registry raises
/// answers `{"raised": <its text>}`, so an assertion reports it.
async fn create(registry: &ToolRegistry, context: ToolContext, arguments: Value) -> Value {
    match registry
        .call(TASKS, "create_task", context, arguments)
        .await
    {
        Ok(output) => rest_payload(output),
        Err(error) => json!({"raised": error.to_string()}),
    }
}

fn as_session(session: &str) -> ToolContext {
    session_context(session, PROJECT)
}

fn refused(error: &str) -> Value {
    json!({"error": error, "success": false})
}

/// Compare an answer and its text: an agent reads JSON text, so the key order is part of it.
fn assert_answer(answer: &Value, expected: &Value, name: &str) {
    assert_eq!(answer, expected, "{name}");
    assert_eq!(answer.to_string(), expected.to_string(), "{name}");
}

/// The id of the one task titled `title`; empty when none is stored, so the answer's own
/// assertion reports a create that wrote nothing.
async fn id_of(client: &Client, title: &str) -> Result<String> {
    Ok(client
        .query_opt("SELECT id::text FROM tasks WHERE title = $1", &[&title])
        .await?
        .map_or_else(String::new, |row| row.get(0)))
}

/// The stored row of `task` as JSON.
async fn stored(client: &Client, task: &str) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT to_jsonb(t) FROM tasks t WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

/// Every task, link, declared file and dependency row: what a refused create leaves unchanged.
async fn rows(client: &Client) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT 'task ' || to_jsonb(t)::text FROM tasks t
             UNION ALL SELECT 'link ' || to_jsonb(s)::text FROM session_tasks s
             UNION ALL SELECT 'file ' || to_jsonb(f)::text FROM task_affected_files f
             UNION ALL SELECT 'edge ' || to_jsonb(d)::text FROM task_dependencies d
             ORDER BY 1",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// Every dependency edge as (task, depends on, type), sorted.
async fn edges(client: &Client) -> Result<Vec<(String, String, String)>> {
    let mut edges: Vec<_> = client
        .query(
            "SELECT task_id::text, depends_on::text, dep_type FROM task_dependencies",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    edges.sort();
    Ok(edges)
}

fn link(task: &str, action: &str) -> (String, String, String) {
    (task.to_owned(), CALLER.to_owned(), action.to_owned())
}

/// Replay one recorded create: the answer with the new task's id in place of the recording's
/// normalised one, its text, and each recorded added row.
fn replay_create(case: &Case, checkout: bool) -> Result<()> {
    with_database_url(async |url, client| {
        let (context, _policy) = seed_recorded(&client, case, None).await?;
        let _checkout = if checkout {
            Some(Checkout::register(&client, case.project).await?)
        } else {
            None
        };
        let recording = parsed(case.json);
        let arguments = recording["invocation"]["arguments"].clone();
        let title = arguments["title"].as_str().expect("title").to_owned();
        let answer = create(
            &create_registry(&url, configured(None))?,
            context,
            arguments,
        )
        .await;
        let id = id_of(&client, &title).await?;
        let recorded = parsed(&case.json.replace("@uuid:1@", &id));
        assert_answer(&answer, &recorded["response"], case.name);
        for delta in recorded["db_delta"].as_array().expect("recorded delta") {
            let added = delta["recorded"]["added"].as_array().expect("added rows");
            if delta["table"] == "task_dependencies" {
                let expected: Vec<_> = added
                    .iter()
                    .map(|row| {
                        let text = |key: &str| row[key].as_str().expect("edge text").to_owned();
                        (text("task_id"), text("depends_on"), text("dep_type"))
                    })
                    .collect();
                assert_eq!(edges(&client).await?, expected, "{}", case.name);
                continue;
            }
            assert_eq!(added.is_empty(), id.is_empty(), "{}", case.name);
            for row in added {
                let task = stored(&client, &id).await?;
                for (column, value) in row.as_object().expect("recorded row") {
                    assert_eq!(&task[column], value, "{}: {column}", case.name);
                }
            }
        }
        Ok(())
    })
}

#[test]
fn create_task_replays_pythons_recorded_calls() -> Result<()> {
    replay_create(
        &create_case!(
            "tasks_mcp_create_task_ok",
            "6ccaa446-7b3b-565f-94f1-036e07b364bf",
            ""
        ),
        false,
    )?;
    replay_create(
        &create_case!(
            "tasks_mcp_create_task_parent_not_found",
            "8151f265-1ebd-5f70-a515-7c07f0632439",
            ""
        ),
        false,
    )?;
    replay_create(
        &create_case!(
            "tasks_mcp_create_task_targets_not_found",
            "01447393-6b9a-5ff3-a8c0-eae20317d8ae",
            ""
        ),
        true,
    )?;
    // With no earlier warning, `dependency_errors` precedes `warning`.
    replay_create(
        &create_case!(
            "tasks_mcp_create_task_dependency_cycle",
            "f4315847-47dc-52f3-b997-c11aea5330af",
            include_str!(
                "../../../../tests/contracts/v3/seeds/tasks_mcp_create_task_dependency_cycle.sql"
            )
        ),
        false,
    )
}

#[test]
fn create_task_writes_every_field_the_link_and_the_declared_files() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let checkout = Checkout::register(&client, PROJECT).await?;
        fs::write(checkout.0.join("present.rs"), "synthetic")?;
        let answer = create(
            &create_registry(&url, configured(None))?,
            as_session(CALLER),
            json!({
                "title": "Every field",
                "category": "code",
                "description": "Targets: present.rs",
                "priority": 1,
                "task_type": "bug",
                "parent_task_id": "#1",
                "labels": ["alpha", "security-review"],
                "validation_criteria": "It works.",
                "implementation_domain": "backend",
                "start_date": "2026-03-01",
                "due_date": "2026-03-15",
                "additional_skills": ["synthetic-skill"],
                "affected_files": ["present.rs", "present.rs"],
            }),
        )
        .await;
        let id = id_of(&client, "Every field").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {"id": id, "seq_num": 3, "ref": "#3"}}),
            "every field",
        );
        let task = stored(&client, &id).await?;
        for (column, expected) in [
            ("project_id", json!(PROJECT)),
            ("description", json!("Targets: present.rs")),
            ("priority", json!(1)),
            ("task_type", json!("bug")),
            ("category", json!("code")),
            ("parent_task_id", json!(OPEN_TASK)),
            ("path_cache", json!("1.3")),
            ("labels", json!(["alpha", "security-review"])),
            ("validation_criteria", json!("It works.")),
            ("implementation_domain", json!("backend")),
            ("start_date", json!("2026-03-01")),
            ("due_date", json!("2026-03-15")),
            ("additional_skills", json!(["synthetic-skill"])),
            ("created_in_session_id", json!(CALLER)),
            ("claimed_by_session_id", Value::Null),
        ] {
            assert_eq!(task[column], expected, "{column}");
        }
        let files: Vec<(String, String)> = client
            .query(
                "SELECT file_path, annotation_source FROM task_affected_files
                 WHERE task_id = $1::text::uuid",
                &[&id],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        assert_eq!(files, [("present.rs".to_owned(), "hypothesis".to_owned())]);
        assert_eq!(session_task_links(&client).await?, [link(&id, "created")]);
        Ok(())
    })
}

/// The configured full answer is `Task.to_dict()`, as the native read serves it.
#[test]
fn create_task_answers_the_whole_task_when_configured() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let answer = create(
            &create_registry(&url, configured(Some(true)))?,
            as_session(CALLER),
            json!({"title": "Whole task", "category": "docs", "due_date": "2026-03-15"}),
        )
        .await;
        let id = id_of(&client, "Whole task").await?;
        let task = gobby_tasks::detail::load_task(&client, &id).await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": task}),
            "whole task",
        );
        assert_eq!(answer["result"]["due_date"], "2026-03-15");
        Ok(())
    })
}

/// `gobby-tasks.show_result_on_create` is live: Python reads it from each operation's epoch
/// (`mcp_proxy/tools/tasks/_context.py:99-107`, `_crud.py:307`), so one registry answers the ids,
/// then the whole task, then the ids again as the epoch changes under it (RED 5228, #26999).
#[test]
fn create_task_reads_show_result_on_create_live() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let (publisher, config) = config_channel(ConfigEpoch::unpublished());
        let registry = create_registry(&url, config)?;
        let mut answers = Vec::new();
        for (title, show) in [
            ("Before", None),
            ("Whole", Some(true)),
            ("After", Some(false)),
        ] {
            if let Some(show) = show {
                let read = || async move { Ok::<_, Infallible>(epoch(show)) };
                assert!(publisher.reload(read).await?, "{title}: epoch published");
            }
            let arguments = json!({"title": title, "category": "docs"});
            answers.push(create(&registry, as_session(CALLER), arguments).await);
        }
        let ids = |id: String, seq: i64| {
            let reference = format!("#{seq}");
            json!({"success": true, "result": {"id": id, "seq_num": seq, "ref": reference}})
        };
        let whole =
            gobby_tasks::detail::load_task(&client, &id_of(&client, "Whole").await?).await?;
        let expected = vec![
            ids(id_of(&client, "Before").await?, 3),
            json!({"success": true, "result": whole}),
            ids(id_of(&client, "After").await?, 5),
        ];
        assert_answer(
            &Value::from(answers),
            &Value::from(expected),
            "the ids, the whole task, the ids",
        );
        Ok(())
    })
}

/// Each call would also trip refusals below it, so the answers pin Python's order.
#[test]
fn create_task_refuses_in_pythons_order_and_writes_nothing() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let registry = create_registry(&url, configured(None))?;
        let before = rows(&client).await?;
        let sessionless = ToolContext {
            project_id: Some(PROJECT.to_owned()),
            machine_id: Some(MACHINE.to_owned()),
            ..Default::default()
        };
        let with_targets = |extra: Value| {
            let mut arguments = json!({
                "title": "Refused",
                "category": "code",
                "affected_files": ["missing.rs"],
            });
            for (key, value) in extra.as_object().expect("an object") {
                arguments[key] = value.clone();
            }
            arguments
        };
        let everything = json!({
            "project": "nowhere", "labels": ["live-session"], "parent_task_id": "#9090"
        });
        let cases = [
            (
                "no session",
                sessionless,
                with_targets(everything.clone()),
                refused("No session context available. Ensure session_id is set."),
            ),
            (
                "unknown session",
                as_session(UNKNOWN_SESSION),
                with_targets(everything.clone()),
                refused(&format!(
                    "Cannot resolve session '{UNKNOWN_SESSION}': \
                     Session '{UNKNOWN_SESSION}' not found"
                )),
            ),
            (
                "unknown project",
                as_session(HEADLESS),
                with_targets(everything),
                refused("Project not found: nowhere"),
            ),
            (
                "headless live-session label",
                as_session(HEADLESS),
                with_targets(json!({"labels": ["live-session"], "parent_task_id": "#9090"})),
                refused(
                    "Changing the live-session label requires an interactive terminal session.",
                ),
            ),
            (
                "spawned live-session label",
                as_session(SPAWNED),
                with_targets(json!({"labels": ["live-session"], "parent_task_id": "#9090"})),
                refused("Spawned and automated sessions cannot change the live-session label."),
            ),
            (
                "missing parent",
                as_session(CALLER),
                with_targets(json!({"parent_task_id": "#9090"})),
                refused("Invalid parent_task_id: Task #9090 not found in project"),
            ),
            (
                "no checkout for the targets, before the closed parent",
                as_session(CALLER),
                with_targets(json!({"parent_task_id": "#2"})),
                json!({
                    "success": false,
                    "error": format!("no checkout for machine {MACHINE} project {PROJECT}"),
                    "error_type": "checkout_unresolved",
                }),
            ),
            (
                "closed parent",
                as_session(CALLER),
                json!({"title": "Refused", "category": "code", "parent_task_id": "#2"}),
                json!({
                    "success": false,
                    "status": "error",
                    "error": "Parent task #2 is closed. Reopen it, or choose an open parent, \
                              before attaching work to it.",
                    "error_code": "PARENT_TASK_CLOSED",
                    "parent_task_id": CLOSED_TASK,
                    "parent_task_ref": "#2",
                    "message": "Task was not created. Parent task #2 is closed. Reopen it, or \
                                choose an open parent, before attaching work to it. Use \
                                reopen_task(task_id=\"#2\") if this work belongs under it, or \
                                create it under an open parent.",
                }),
            ),
        ];
        for (name, context, arguments, expected) in cases {
            let answer = create(&registry, context, arguments).await;
            assert_answer(&answer, &expected, name);
            assert_eq!(rows(&client).await?, before, "{name}");
        }
        Ok(())
    })
}

/// A task under [`OPEN_TASK`], with the higher id.
const CHILD_TASK: &str = "d9200000-0000-4000-8000-000000000024";

async fn seed_child(client: &Client) -> Result<()> {
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, parent_task_id)
             VALUES ($1::text::uuid, $2::text::uuid, 'create fixture', 4, '1.4',
                     $3::text::uuid)",
            &[&CHILD_TASK, &PROJECT, &OPEN_TASK],
        )
        .await?;
    Ok(())
}

/// Each case holds the first lock of another writer until the create waits for it. That writer
/// takes `next` afterwards, so a create that already held `next` would deadlock with it.
#[test]
fn create_task_waits_for_a_lock_before_it_holds_that_writers_next_one() -> Result<()> {
    with_database_url(async |url, mut client| {
        seed(&client).await?;
        seed_child(&client).await?;
        let registry = claiming_registry(&url, Some(Activity::new(&url, true)?))?;
        let advisory = |key: String| {
            format!("SELECT 1 FROM (SELECT pg_advisory_xact_lock(hashtext('{key}'))) AS held")
        };
        let task = |id: &str| format!("SELECT 1 FROM tasks WHERE id = '{id}' FOR UPDATE");
        let session =
            format!("SELECT 1 FROM sessions WHERE id = '{CALLER}' FOR UPDATE SKIP LOCKED");
        let variables = format!("session_variable:{CALLER}");
        let variables_free =
            format!("SELECT 1 WHERE pg_try_advisory_xact_lock(hashtext('{variables}'))");
        let live = json!(["live-session"]);
        let mut held = Vec::new();
        for (name, first, next, extra) in [
            (
                "another create of this session",
                advisory(format!("task_seq:{PROJECT}")),
                &session,
                json!({"labels": live}),
            ),
            (
                "another create with dependencies",
                advisory("task_dependency_mutation".to_owned()),
                &session,
                json!({"labels": live, "depends_on": [OPEN_TASK]}),
            ),
            (
                "a status change, with the label",
                advisory(variables.clone()),
                &session,
                json!({"labels": live, "claim": true}),
            ),
            (
                "a status change, without the label",
                advisory(variables),
                &session,
                json!({"claim": true}),
            ),
            (
                "a settlement of the claim on the parent",
                task(OPEN_TASK),
                &variables_free,
                json!({"parent_task_id": OPEN_TASK, "claim": true}),
            ),
            (
                "a settlement of the claim on a blocked task",
                task(OPEN_TASK),
                &variables_free,
                json!({"blocks": [OPEN_TASK], "claim": true}),
            ),
            (
                "a reopen of the parent's child",
                task(CHILD_TASK),
                &format!("{} SKIP LOCKED", task(OPEN_TASK)),
                json!({"parent_task_id": OPEN_TASK, "blocks": [CHILD_TASK]}),
            ),
        ] {
            let mut arguments = json!({"title": name, "category": "manual"});
            for (name, value) in extra.as_object().expect("extra arguments") {
                arguments[name] = value.clone();
            }
            let gate = client.transaction().await?;
            gate.query_one(&first, &[]).await?;
            let probe = async {
                let waited = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let waiting: bool = gate
                            .query_one(
                                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                                    AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                                &[],
                            )
                            .await?
                            .get(0);
                        if waiting {
                            return Ok::<_, tokio_postgres::Error>(());
                        }
                        // test-quality: allow SLEEP_IN_TEST -- bounded poll for the create to wait on the held lock
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                // `next` answers no row when the waiting create already holds it.
                let free = gate.query_opt(next, &[]).await;
                gate.rollback().await?;
                waited.with_context(|| format!("the create never waited for {name}"))??;
                Ok::<_, anyhow::Error>(free?.is_some())
            };
            let (free, answer) =
                tokio::join!(probe, create(&registry, as_session(CALLER), arguments));
            let free = free?;
            assert_eq!(answer["success"], true, "{name}: {answer}");
            assert_eq!(answer.get("dependency_errors"), None, "{name}");
            if !free {
                held.push(name);
            }
        }
        assert!(held.is_empty(), "the create could deadlock with {held:?}");
        Ok(())
    })
}

/// A labelled create reads the caller's session row, and a claiming one then writes it.
#[test]
fn a_plain_and_a_claiming_create_of_one_session_both_finish() -> Result<()> {
    with_database_url(async |url, mut client| {
        seed(&client).await?;
        let registry = claiming_registry(&url, Some(Activity::new(&url, true)?))?;
        let gate = client.transaction().await?;
        gate.query_one(
            "SELECT 1 FROM (SELECT pg_advisory_xact_lock(hashtext($1))) AS held",
            &[&format!("task_seq:{PROJECT}")],
        )
        .await?;
        let waiting = async |creates: i64| -> Result<()> {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let waiting: i64 = gate
                        .query_one(
                            "SELECT count(DISTINCT pid) FROM pg_locks WHERE NOT granted
                             AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                            &[],
                        )
                        .await?
                        .get(0);
                    if waiting == creates {
                        return Ok::<_, tokio_postgres::Error>(());
                    }
                    // test-quality: allow SLEEP_IN_TEST -- bounded poll for the creates to wait on the held lock
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .with_context(|| format!("{creates} creates must wait"))??;
            Ok(())
        };
        let claiming = create(
            &registry,
            as_session(CALLER),
            json!({"title": "Claiming", "category": "manual", "claim": true}),
        );
        let plain = async {
            // The claiming create is first in the queue for the held lock.
            waiting(1).await?;
            let plain = create(
                &registry,
                as_session(CALLER),
                json!({"title": "Plain", "category": "manual", "labels": ["live-session"]}),
            );
            let release = async {
                waiting(2).await?;
                gate.batch_execute("COMMIT").await?;
                Ok::<_, anyhow::Error>(())
            };
            let (plain, released) = tokio::join!(plain, release);
            released?;
            Ok::<_, anyhow::Error>(plain)
        };
        let (claiming, plain) = tokio::join!(claiming, plain);
        assert_eq!(claiming["success"], true, "claiming: {claiming}");
        let plain = plain?;
        assert_eq!(plain["success"], true, "plain: {plain}");
        Ok(())
    })
}

/// An unspawned terminal session may file a live-session task (ruling c09988f7: without
/// Python's instruction-loaded gate).
#[test]
fn create_task_files_a_live_session_task_from_a_terminal() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let answer = create(
            &create_registry(&url, configured(None))?,
            as_session(CALLER),
            json!({"title": "Live", "category": "manual", "labels": ["live-session"]}),
        )
        .await;
        let id = id_of(&client, "Live").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {"id": id, "seq_num": 3, "ref": "#3"}}),
            "live",
        );
        assert_eq!(
            stored(&client, &id).await?["labels"],
            json!(["live-session"])
        );
        Ok(())
    })
}

/// A project-scoped reference that finds nothing reads `not found`; any other refusal, an
/// unknown UUID included, is Python's `ValueError` and reads `Invalid ref`. The good edges stay.
#[test]
fn create_task_reports_each_failed_dependency_and_keeps_the_rest() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let answer = create(
            &create_registry(&url, configured(None))?,
            as_session(CALLER),
            json!({
                "title": "Dependencies",
                "category": "code",
                "blocks": ["#1", "#99", MISSING_TASK, "#3"],
                "depends_on": ["2", "1.9", "bogus", "#x", "#3", "#1"],
            }),
        )
        .await;
        let id = id_of(&client, "Dependencies").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {
                "id": id,
                "seq_num": 3,
                "ref": "#3",
                "dependency_errors": [
                    "Task '#99' not found (blocks)",
                    format!("Invalid ref '{MISSING_TASK}' (blocks): Task {MISSING_TASK} not found"),
                    "Invalid ref '#3' (blocks): Task cannot depend on itself",
                    "Task '1.9' not found",
                    "Invalid ref 'bogus': Task bogus not found",
                    "Task '#x' not found",
                    "Invalid ref '#3': Task cannot depend on itself",
                    "Cycle detected for '#1'",
                ],
                "warning": "Task created but 8 dependency(s) failed",
            }}),
            "dependencies",
        );
        let edge = |task: &str, on: &str| (task.to_owned(), on.to_owned(), "blocks".to_owned());
        let mut expected = vec![edge(OPEN_TASK, &id), edge(&id, CLOSED_TASK)];
        expected.sort();
        assert_eq!(edges(&client).await?, expected);
        Ok(())
    })
}

#[test]
fn create_task_replays_pythons_recorded_claim() -> Result<()> {
    let case = create_case!(
        "tasks_mcp_create_task_with_claim",
        "edf17d44-e126-517e-8886-23558daca01f",
        ""
    );
    with_database_url(async |url, client| {
        let (context, _policy) = seed_recorded(&client, &case, None).await?;
        let session = context.session_id.clone().expect("the recorded session");
        let recording = parsed(case.json);
        let arguments = recording["invocation"]["arguments"].clone();
        let registry = claiming_registry(&url, Some(Activity::new(&url, true)?))?;
        let answer = create(&registry, context, arguments).await;
        let id = id_of(&client, "Synthetic claimed new task").await?;
        // The task is the first id of the answer and of the `tasks` rows, the session the second.
        let recorded = parsed(
            &case
                .json
                .replace("@uuid:1@", &id)
                .replace("@uuid:2@", &session),
        );
        assert_answer(&answer, &recorded["response"], case.name);
        let added = |delta: usize| {
            recorded["db_delta"][delta]["recorded"]["added"]
                .as_array()
                .expect("added rows")
        };
        let task = stored(&client, &id).await?;
        for (column, value) in added(0)[0].as_object().expect("recorded row") {
            assert_eq!(&task[column], value, "{column}");
        }
        // The link rows number the session first, so only their actions are read from them.
        let links: Vec<_> = added(1)
            .iter()
            .map(|row| {
                let action = row["action"].as_str().expect("action").to_owned();
                (id.clone(), session.clone(), action)
            })
            .collect();
        assert_eq!(session_task_links(&client).await?, links);
        Ok(())
    })
}

/// `create_task_for_agent` (`_creation.py:70-107`): the new task is claimed, linked and selected
/// in the caller's variables as it is created. The session is marked active first, and its
/// claimed-task skill variables stay the hook observer's to write (ruling 32194f9f).
#[test]
fn create_task_claims_in_the_callers_project() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        pause(&client, CALLER).await?;
        seed_variables(&client, CALLER, &stale_skill_variables()).await?;
        let activity = Activity::new(&url, true)?;
        let registry = claiming_registry(&url, Some(Arc::clone(&activity)))?;
        let mut variables = stale_skill_variables();
        variables["task_claimed"] = json!(true);
        let mut links = Vec::new();
        for (seq, project) in (3..).zip([None, Some("create"), Some(PROJECT)]) {
            let title = format!("Claimed {seq}");
            let reference = format!("#{seq}");
            let mut arguments = json!({"title": title, "category": "code", "claim": true});
            if let Some(project) = project {
                arguments["project"] = json!(project);
            }
            let answer = create(&registry, as_session(CALLER), arguments).await;
            let id = id_of(&client, &title).await?;
            assert_answer(
                &answer,
                &json!({"success": true, "result": {"id": id, "seq_num": seq, "ref": reference}}),
                &title,
            );
            assert_eq!(activity.take_asked(), [CALLER], "{title}");
            assert_eq!(
                stored(&client, &id).await?["claimed_by_session_id"],
                CALLER,
                "{title}"
            );
            let started: Vec<String> = client
                .query(
                    "SELECT by_actor FROM task_lifecycle_events
                     WHERE task_id = $1::text::uuid AND to_state = 'claim:started'",
                    &[&id],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            assert_eq!(started, [CALLER], "{title}");
            links.extend([link(&id, "claimed"), link(&id, "created")]);
            variables["claimed_tasks"][&id] = json!(reference);
            variables["active_task_id"] = json!(id);
        }
        assert_eq!(status_of(&client, CALLER).await?, "active");
        links.sort();
        assert_eq!(session_task_links(&client).await?, links);
        let written = variables_of(&client, CALLER).await?;
        for (name, expected) in variables.as_object().expect("variables") {
            assert_eq!(&written[name], expected, "{name}");
        }
        Ok(())
    })
}

/// A session that cannot be marked active still files the task, unclaimed. The warning is set
/// before the targets and the dependencies are checked, so it leads them, as the other claim
/// warning does. With no writer bound no session can be marked active.
#[test]
fn create_task_drops_a_claim_it_cannot_confirm() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let _checkout = Checkout::register(&client, PROJECT).await?;
        let refusing = Activity::new(&url, false)?;
        let registry = claiming_registry(&url, Some(Arc::clone(&refusing)))?;
        let claiming = |title: &str| json!({"title": title, "category": "code", "claim": true});
        let answer = create(&registry, as_session(CALLER), claiming("Unclaimed")).await;
        let first = id_of(&client, "Unclaimed").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {
                "id": first, "seq_num": 3, "ref": "#3", "warning": INACTIVE_CLAIM,
            }}),
            "refused alone",
        );
        assert_eq!(refusing.take_asked(), [CALLER]);

        let mut arguments = claiming("Unclaimed again");
        arguments["affected_files"] = json!(["missing.rs"]);
        arguments["depends_on"] = json!(["#99"]);
        let unbound = claiming_registry(&url, None)?;
        let answer = create(&unbound, as_session(CALLER), arguments).await;
        let second = id_of(&client, "Unclaimed again").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {
                "id": second,
                "seq_num": 4,
                "ref": "#4",
                "warning": format!("{INACTIVE_CLAIM}; Task created but 1 dependency(s) failed"),
                "targets_not_found": ["missing.rs"],
                "dependency_errors": ["Task '#99' not found"],
            }}),
            "no writer bound, with the rest",
        );
        for id in [&first, &second] {
            assert_eq!(
                stored(&client, id).await?["claimed_by_session_id"],
                Value::Null
            );
        }
        let mut links = vec![link(&first, "created"), link(&second, "created")];
        links.sort();
        assert_eq!(session_task_links(&client).await?, links);
        Ok(())
    })
}

/// Python commits the activity before it creates, so a create refused later keeps it. A parent
/// that does not resolve refuses before the session is confirmed.
#[test]
fn create_task_keeps_the_confirmed_activity_when_it_refuses() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        pause(&client, CALLER).await?;
        let activity = Activity::new(&url, true)?;
        let registry = claiming_registry(&url, Some(Arc::clone(&activity)))?;
        let before = rows(&client).await?;
        let under = |parent: &str| {
            json!({
                "title": "Refused", "category": "code", "claim": true, "parent_task_id": parent,
            })
        };
        assert_answer(
            &create(&registry, as_session(CALLER), under("#9090")).await,
            &refused("Invalid parent_task_id: Task #9090 not found in project"),
            "missing parent",
        );
        assert_eq!(activity.take_asked(), Vec::<String>::new());
        assert_eq!(status_of(&client, CALLER).await?, "paused");

        let answer = create(&registry, as_session(CALLER), under("#2")).await;
        assert_eq!(answer["error_code"], "PARENT_TASK_CLOSED", "{answer}");
        assert_eq!(activity.take_asked(), [CALLER]);
        assert_eq!(status_of(&client, CALLER).await?, "active");
        assert_eq!(rows(&client).await?, before);
        Ok(())
    })
}

/// A claim for another project is dropped with Python's warning. That warning is set first, so
/// `warning` precedes `targets_not_found` and `dependency_errors`. The parent, the targets and
/// the dependencies resolve in the task's project. The session is never confirmed.
#[test]
fn create_task_in_another_project_ignores_the_claim_and_resolves_there() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let _checkout = Checkout::register(&client, PEER).await?;
        let activity = Activity::new(&url, true)?;
        let registry = claiming_registry(&url, Some(Arc::clone(&activity)))?;
        let answer = create(
            &registry,
            as_session(CALLER),
            json!({
                "title": "Elsewhere",
                "category": "code",
                "project": PEER_NAME,
                "claim": true,
            }),
        )
        .await;
        let first = id_of(&client, "Elsewhere").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {
                "id": first, "seq_num": 2, "ref": "#2", "warning": FOREIGN_CLAIM,
            }}),
            "claim alone",
        );
        let answer = create(
            &registry,
            as_session(CALLER),
            json!({
                "title": "Elsewhere again",
                "category": "code",
                "project": PEER,
                "claim": true,
                "parent_task_id": "#1",
                "affected_files": ["missing.rs"],
                "depends_on": ["#2", "#99"],
            }),
        )
        .await;
        let second = id_of(&client, "Elsewhere again").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {
                "id": second,
                "seq_num": 3,
                "ref": "#3",
                "warning": format!("{FOREIGN_CLAIM}; Task created but 1 dependency(s) failed"),
                "targets_not_found": ["missing.rs"],
                "dependency_errors": ["Task '#99' not found"],
            }}),
            "claim with the rest",
        );
        let task = stored(&client, &second).await?;
        assert_eq!(task["project_id"], PEER);
        assert_eq!(task["parent_task_id"], PEER_TASK);
        assert_eq!(task["created_in_session_id"], CALLER);
        assert_eq!(task["claimed_by_session_id"], Value::Null);
        assert_eq!(activity.take_asked(), Vec::<String>::new());
        assert_eq!(
            edges(&client).await?,
            [(second.clone(), first.clone(), "blocks".to_owned())]
        );
        let mut links = session_task_links(&client).await?;
        links.sort();
        let mut expected = vec![link(&first, "created"), link(&second, "created")];
        expected.sort();
        assert_eq!(links, expected);
        Ok(())
    })
}

/// Refuse every insert into `table` that satisfies `condition`.
async fn refuse_inserts(client: &Client, table: &str, condition: &str) -> Result<()> {
    client
        .batch_execute(&format!(
            "CREATE FUNCTION refuse_insert() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN RAISE EXCEPTION 'synthetic refusal'; END $$;
             CREATE TRIGGER refuse_insert BEFORE INSERT ON {table}
                 FOR EACH ROW WHEN ({condition}) EXECUTE FUNCTION refuse_insert();"
        ))
        .await?;
    Ok(())
}

/// Python logs a failed `created` link and goes on; the savepoint keeps the rest of the create.
#[test]
fn create_task_survives_a_failed_created_link() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        refuse_inserts(&client, "session_tasks", "NEW.action = 'created'").await?;
        let answer = create(
            &create_registry(&url, configured(None))?,
            as_session(CALLER),
            json!({"title": "Unlinked", "category": "code", "depends_on": ["#1"]}),
        )
        .await;
        let id = id_of(&client, "Unlinked").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {"id": id, "seq_num": 3, "ref": "#3"}}),
            "unlinked",
        );
        assert!(session_task_links(&client).await?.is_empty());
        assert_eq!(
            edges(&client).await?,
            [(id, OPEN_TASK.to_owned(), "blocks".to_owned())]
        );
        Ok(())
    })
}

/// Ruling b7bc9344: one transaction. A failed declared-file write raises as in Python, but
/// leaves no task, where Python has already committed one.
#[test]
fn create_task_leaves_no_task_when_a_required_step_fails() -> Result<()> {
    with_database_url(async |url, client| {
        seed(&client).await?;
        let _checkout = Checkout::register(&client, PROJECT).await?;
        let registry = create_registry(&url, configured(None))?;
        refuse_inserts(
            &client,
            "task_affected_files",
            "NEW.file_path = 'refused.rs'",
        )
        .await?;
        let declaring = |file: &str| json!({"title": format!("Files {file}"), "category": "code", "affected_files": [file]});
        let answer = create(&registry, as_session(CALLER), declaring("stored.rs")).await;
        let id = id_of(&client, "Files stored.rs").await?;
        assert_answer(
            &answer,
            &json!({"success": true, "result": {
                "id": id, "seq_num": 3, "ref": "#3", "targets_not_found": ["stored.rs"],
            }}),
            "stored",
        );
        let before = rows(&client).await?;
        let answer = create(&registry, as_session(CALLER), declaring("refused.rs")).await;
        assert!(answer.get("raised").is_some(), "{answer}");
        assert_eq!(rows(&client).await?, before);
        Ok(())
    })
}
