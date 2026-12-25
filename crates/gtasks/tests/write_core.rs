mod support;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use axum::http::Request;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::project_metadata;
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::family::TasksFamily;
use gobby_tasks::write::create::{NewTask, create_task};
use gobby_tasks::write::crud::{DeleteMode, Deleted, TaskPatch, Updated, delete_task, update_task};
use gobby_tasks::write::dependencies::{DependencyType, add_dependency, remove_dependency};
#[cfg(unix)]
use gobby_tasks::write::update::{UpdateCheck, update_checked};
use gobby_tasks::write::{ProtectionRefusal, WriteError, protection_refusal};
use serde_json::{Value, json};
use tokio_postgres::Client;

#[cfg(unix)]
use support::FOREIGN_PROJECT;
use support::{BLOCKED, BLOCKED_CHILD, BLOCKER, CHILD, FOREIGN, PROJECT, ROOT, with_database_url};

macro_rules! recording {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../tests/contracts/v3/",
            $name,
            ".json"
        )))?
    };
}

fn native_claims(method: &str, path: &str) -> Result<bool> {
    let (parts, ()) = Request::builder()
        .method(method)
        .uri(path)
        .body(())?
        .into_parts();
    Ok(RouteFamily::<()>::claims(&TasksFamily::new(), &parts))
}

fn task_recording_has_no_changes(case: &Value) {
    assert_eq!(case["db_delta"][0]["table"], "tasks");
    assert_eq!(
        case["db_delta"][0]["recorded"],
        json!({"added": [], "removed": [], "changed": []}),
        "{}",
        case["name"]
    );
}

#[test]
fn create_preserves_allocation_and_atomic_authority() -> Result<()> {
    let created = recording!("tasks_http_create_with_parent");
    let request = &created["request"]["body"];
    let body = &created["response"]["body"];
    let added = &created["db_delta"][0]["recorded"]["added"];
    assert_eq!(created["response"]["status"], 201);
    assert_eq!(body["seq_num"], 2);
    assert_eq!(body["path_cache"], "1.2");
    assert_eq!(body["state"]["name"], "open");
    assert_eq!(body["priority"], 2);
    assert_eq!(body["task_type"], "task");
    assert_eq!(added.as_array().map(Vec::len), Some(1));
    for key in ["parent_task_id", "project_id", "title"] {
        assert_eq!(body[key], request[key]);
        assert_eq!(added[0][key], request[key]);
    }

    let refused = recording!("tasks_http_create_code_without_domain");
    assert_eq!(refused["response"]["status"], 400);
    assert_eq!(
        refused["response"]["body"]["detail"],
        "Code tasks require implementation_domain."
    );
    task_recording_has_no_changes(&refused);

    assert!(
        native_claims("POST", "/api/tasks")?,
        "POST /api/tasks fell through to the proxy"
    );
    Ok(())
}

#[test]
fn patch_and_delete_keep_tree_and_postcommit_intent() -> Result<()> {
    assert_empty_patch_recording()?;
    assert_branch_move_recording()?;

    let omitted = recording!("tasks_http_update_title");
    assert_eq!(omitted["response"]["status"], 200);
    let changed = &omitted["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed.as_array().map(Vec::len), Some(1));
    assert_eq!(changed[0]["column"], "title");

    let explicit_null = recording!("tasks_http_update_null_description");
    assert_eq!(explicit_null["response"]["status"], 200);
    assert_eq!(
        explicit_null["response"]["body"]["description"],
        Value::Null
    );
    let changed = &explicit_null["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed[0]["column"], "description");
    assert!(changed[0]["before"].is_string());
    assert_eq!(changed[0]["after"], Value::Null);

    let invalid = recording!("tasks_http_update_unknown_field");
    assert_eq!(invalid["response"]["status"], 400);
    assert_eq!(
        invalid["response"]["body"]["detail"],
        "Unsupported task field(s): status."
    );
    task_recording_has_no_changes(&invalid);

    let detached = recording!("tasks_http_update_null_parent_task_id");
    assert_eq!(detached["response"]["status"], 200);
    let changed = &detached["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed[0]["column"], "parent_task_id");
    assert!(changed[0]["before"].is_string());
    assert_eq!(changed[0]["after"], Value::Null);
    assert_eq!(changed[1]["column"], "path_cache");
    assert_eq!(changed[1]["before"], "1.2");
    assert_eq!(changed[1]["after"], "2");

    let deleted = recording!("tasks_http_delete_vacated_parent");
    assert_eq!(deleted["response"]["status"], 200);
    let delta = &deleted["db_delta"][0]["recorded"];
    assert_eq!(delta["removed"][0]["id"], deleted["response"]["body"]["id"]);
    assert_eq!(
        delta["changed"][1]["key"]["id"],
        delta["removed"][0]["parent_task_id"]
    );
    assert_eq!(delta["changed"][1]["column"], "state_bucket");
    assert_eq!(delta["changed"][1]["before"], "open");
    assert_eq!(delta["changed"][1]["after"], "closed");

    let path = deleted["request"]["path"]
        .as_str()
        .expect("recorded task path");
    assert!(
        native_claims("PATCH", path)?,
        "PATCH {path} fell through to the proxy"
    );
    assert!(
        native_claims("DELETE", path)?,
        "DELETE {path} fell through to the proxy"
    );
    Ok(())
}

fn assert_empty_patch_recording() -> Result<()> {
    let recorded = recording!("tasks_http_update_empty_body");
    assert_eq!(recorded["request"]["body"], json!({}));
    assert_eq!(recorded["response"]["status"], 200);
    let task = &recorded["response"]["body"];
    assert_eq!(task["id"], "a42f0522-f299-5fa1-86aa-62b271360001");
    assert_eq!(task["title"], "Synthetic original task");
    assert_eq!(task["ref"], "#1");
    assert_eq!(task["state"]["name"], "open");
    assert_eq!(task.get("owner_session_ref"), Some(&Value::Null));
    task_recording_has_no_changes(&recorded);
    Ok(())
}

fn assert_branch_move_recording() -> Result<()> {
    let recorded = recording!("tasks_http_update_branch_parent");
    assert_eq!(recorded["response"]["status"], 200);
    let branch = "f3988fec-8b81-576d-a6a2-9489a14a0002";
    let descendant = "f3988fec-8b81-576d-a6a2-9489a14a0003";
    let old_parent = "f3988fec-8b81-576d-a6a2-9489a14a0001";
    let new_parent = "f3988fec-8b81-576d-a6a2-9489a14a0004";
    let task = &recorded["response"]["body"];
    assert_eq!(task["id"], branch);
    assert_eq!(task["parent_task_id"], new_parent);
    assert_eq!(task["path_cache"], "4.2");
    assert_eq!(recorded["db_delta"][0]["table"], "tasks");
    assert_eq!(
        recorded["db_delta"][0]["recorded"],
        json!({
            "added": [],
            "removed": [],
            "changed": [
                {"key": {"id": branch}, "column": "parent_task_id", "before": old_parent, "after": new_parent},
                {"key": {"id": branch}, "column": "path_cache", "before": "1.2", "after": "4.2"},
                {"key": {"id": descendant}, "column": "path_cache", "before": "1.2.3", "after": "4.2.3"}
            ]
        })
    );
    Ok(())
}

#[test]
fn blocking_edges_serialize_with_python() -> Result<()> {
    let repeat = recording!("tasks_http_dependency_add_repeat");
    let body = &repeat["response"]["body"];
    assert_eq!(repeat["response"]["status"], 201);
    assert_eq!(body["id"], 901201);
    assert_eq!(body["depends_on"], repeat["request"]["body"]["depends_on"]);
    assert_eq!(
        repeat["db_delta"][0]["recorded"]["changed"][0]["column"],
        "updated_at"
    );
    assert_eq!(
        repeat["db_delta"][1]["recorded"],
        json!({"added": [], "removed": [], "changed": []})
    );

    let partial = recording!("tasks_mcp_create_task_dependency_cycle");
    let result = &partial["response"]["result"];
    assert_eq!(partial["response"]["success"], true);
    assert_eq!(
        result["dependency_errors"],
        json!(["Cycle detected for '#1'"])
    );
    assert_eq!(
        partial["db_delta"][0]["recorded"]["added"][0]["id"],
        result["id"]
    );
    let edge = &partial["db_delta"][1]["recorded"]["added"][0];
    assert_ne!(edge["task_id"], result["id"]);
    assert_eq!(edge["depends_on"], result["id"]);
    assert_eq!(edge["dep_type"], "blocks");

    let self_edge = recording!("tasks_mcp_add_dependency_self");
    assert_eq!(
        self_edge["response"]["error"],
        "Task cannot depend on itself"
    );
    let cycle = recording!("tasks_mcp_add_dependency_real_cycle");
    assert_eq!(cycle["response"]["success"], false);
    assert!(
        cycle["response"]["error"]
            .as_str()
            .is_some_and(|error| error.ends_with("would create a cycle"))
    );
    for refused in [self_edge, cycle] {
        assert_eq!(refused["db_delta"][0]["table"], "task_dependencies");
        assert_eq!(
            refused["db_delta"][0]["recorded"],
            json!({"added": [], "removed": [], "changed": []})
        );
    }

    let path = repeat["request"]["path"]
        .as_str()
        .expect("recorded dependency path");
    let claims_add = native_claims("POST", path)?;
    let claims_remove = native_claims(
        "DELETE",
        &format!(
            "{path}/{}",
            body["depends_on"].as_str().expect("recorded blocker")
        ),
    )?;
    assert!(
        claims_add && claims_remove,
        "dependency dispatch fell through to the proxy: HTTP add={claims_add}, remove={claims_remove}"
    );
    Ok(())
}

#[test]
fn mutation_scope_policy_and_fence_fail_closed() -> Result<()> {
    assert_allowed_python_update_recordings()?;
    assert_foreign_claim_refusal_recording()?;

    let protected = recording!("tasks_mcp_authority_protected_update");
    assert_eq!(protected["response"]["success"], false);
    assert_eq!(
        protected["response"]["error"],
        "Task mutation refused: task #1 is a protected subtree root."
    );
    task_recording_has_no_changes(&protected);

    let unconfined = recording!("tasks_mcp_authority_foreign_project_update");
    assert_eq!(unconfined["response"]["success"], true);
    let changed = &unconfined["db_delta"][0]["recorded"]["changed"];
    assert_eq!(changed.as_array().map(Vec::len), Some(1));
    assert_eq!(changed[0]["column"], "title");
    assert_ne!(changed[0]["before"], changed[0]["after"]);
    Ok(())
}

fn assert_allowed_python_update_recordings() -> Result<()> {
    let allowed = [
        // Dormant on S1. Python skips mutation checks without a caller.
        // src/gobby/mcp_proxy/tools/tasks/_authorization.py:141-143.
        recording!("tasks_mcp_update_context_absent"),
        // Dormant on S1 and ruling 7. Python skips checks for the unspawned operator.
        // src/gobby/mcp_proxy/tools/tasks/_authorization.py:147-149.
        recording!("tasks_mcp_update_context_default"),
        // Dormant on S1. Python allows the holder to update their own claimed task.
        // src/gobby/tasks/lifecycle_access.py:84-86.
        recording!("tasks_mcp_update_context_holder"),
        // Dormant on S1. Python skips checks for a definition that opts out.
        // src/gobby/mcp_proxy/tools/tasks/_authorization.py:150-154.
        recording!("tasks_mcp_update_context_opted_out"),
    ];
    for case in allowed {
        let name = &case["name"];
        let args = &case["invocation"]["arguments"];
        assert_eq!(case["response"]["success"], true, "{name}");
        assert_eq!(case["db_delta"][0]["table"], "tasks", "{name}");
        assert_eq!(
            case["db_delta"][0]["recorded"],
            json!({
                "added": [],
                "removed": [],
                "changed": [{
                    "key": {"id": args["task_id"]},
                    "column": "title",
                    "before": "Synthetic original task",
                    "after": "Synthetic renamed task"
                }]
            }),
            "{name}"
        );
    }
    Ok(())
}

fn assert_foreign_claim_refusal_recording() -> Result<()> {
    // Dormant on S1. Python applies the spawned caller's definition and checks the claim.
    // src/gobby/mcp_proxy/tools/tasks/_authorization.py:150-159 and
    // src/gobby/tasks/lifecycle_access.py:84-86.
    let case = recording!("tasks_mcp_update_context_spawned");
    assert_eq!(case["response"]["success"], false);
    assert_eq!(
        case["response"]["error"],
        "Task mutation refused: task #1 is claimed by session 'badb532f-6283-50ed-aa5e-4b3ddb74fc63'."
    );
    task_recording_has_no_changes(&case);
    Ok(())
}

const WRITE_APP: &str = "gobby-gdaemon-task-write-test";
const WRITE_TOKEN: &str = "task-write-test";

fn with_write_database(test: impl AsyncFnOnce(Client, Pool) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&WRITE_TOKEN],
            )
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: WRITE_APP.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(WRITE_TOKEN, 1));
        test(client, pool).await
    })
}

async fn snapshot_tasks(client: &Client) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t",
            &[],
        )
        .await?
        .get(0))
}

#[test]
fn seam_opposite_blocks_edges_share_the_python_lock() -> Result<()> {
    with_write_database(async |mut client, pool| {
        let before = snapshot_tasks(&client).await?;
        let python = client.transaction().await?;
        // Use Python's advisory key and leave its edge uncommitted while Rust starts.
        python
            .batch_execute("SELECT pg_advisory_xact_lock(hashtext('task_dependency_mutation'))")
            .await?;
        python
            .execute(
                "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
                 VALUES ($1::text::uuid, $2::text::uuid, 'blocks')",
                &[&ROOT, &BLOCKER],
            )
            .await?;
        let rust = tokio::spawn(async move {
            add_dependency(&pool, BLOCKER, ROOT, DependencyType::Blocks).await
        });
        let waited = tokio::time::timeout(Duration::from_secs(5), async {
            while !rust.is_finished() {
                // A transaction can cache pg_stat_activity before Rust connects.
                // Match the held advisory lock directly in the live lock table.
                let waiting: bool = python
                    .query_one(
                        "SELECT EXISTS (
                            SELECT 1 FROM pg_locks held
                            JOIN pg_locks waiter USING (locktype, database, classid, objid, objsubid)
                            WHERE held.pid = pg_backend_pid() AND held.locktype = 'advisory'
                              AND held.granted AND NOT waiter.granted
                        )",
                        &[],
                    )
                    .await?
                    .get(0);
                if waiting {
                    return Ok::<_, tokio_postgres::Error>(true);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(false)
        })
        .await;
        python.commit().await?;
        let result = rust.await?;
        assert!(
            matches!(&result, Err(WriteError::Cycle { task_id, depends_on })
                if task_id == BLOCKER && depends_on == ROOT),
            "opposite Rust edge must refuse after the Python commit: {result:?}"
        );
        assert!(waited??, "Rust never waited for Python's graph lock");
        let edges: Vec<(String, String)> = client
            .query(
                "SELECT task_id::text, depends_on::text FROM task_dependencies
                 WHERE dep_type = 'blocks'
                   AND task_id IN ($1::text::uuid, $2::text::uuid)
                   AND depends_on IN ($1::text::uuid, $2::text::uuid)",
                &[&ROOT, &BLOCKER],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        assert_eq!(edges, [(ROOT.to_owned(), BLOCKER.to_owned())]);
        assert_eq!(snapshot_tasks(&client).await?, before);
        Ok(())
    })
}

async fn stored_edge_id(client: &Client) -> Result<Option<i64>> {
    Ok(client
        .query_opt(
            "SELECT id::bigint FROM task_dependencies
             WHERE task_id = $1::text::uuid AND depends_on = $2::text::uuid AND dep_type = 'blocks'",
            &[&BLOCKED, &BLOCKER],
        )
        .await?
        .map(|row| row.get(0)))
}

async fn dependent_updated_at(client: &Client) -> Result<chrono::DateTime<chrono::Utc>> {
    Ok(client
        .query_one(
            "SELECT updated_at FROM tasks WHERE id = $1::text::uuid",
            &[&BLOCKED],
        )
        .await?
        .get(0))
}

#[test]
fn seam_repeat_blocks_add_preserves_identity_and_bumps_updated_at() -> Result<()> {
    with_write_database(async |client, pool| {
        let before = dependent_updated_at(&client).await?;
        let original = stored_edge_id(&client).await?;
        let result = add_dependency(&pool, BLOCKED, BLOCKER, DependencyType::Blocks).await;
        assert!(
            matches!(&result, Ok(edge) if Some(edge.id) == original),
            "repeated add must return the existing edge ID {original:?}: {result:?}"
        );
        assert_eq!(stored_edge_id(&client).await?, original);
        assert!(dependent_updated_at(&client).await? > before);
        Ok(())
    })
}

#[test]
fn seam_remove_blocks_bumps_updated_at() -> Result<()> {
    with_write_database(async |client, pool| {
        let before = dependent_updated_at(&client).await?;
        let result = remove_dependency(&pool, BLOCKED, BLOCKER, DependencyType::Blocks).await;
        assert!(
            matches!(result, Ok(true)),
            "edge removal must succeed: {result:?}"
        );
        assert_eq!(stored_edge_id(&client).await?, None);
        assert!(dependent_updated_at(&client).await? > before);
        Ok(())
    })
}

#[test]
fn seam_self_edge_refuses_without_changes() -> Result<()> {
    with_write_database(async |client, pool| {
        let before = snapshot_tasks(&client).await?;
        let result = add_dependency(&pool, ROOT, ROOT, DependencyType::Blocks).await;
        assert!(
            matches!(result, Err(WriteError::SelfDependency)),
            "a blocks edge from or to the same task must refuse: {result:?}"
        );
        let self_edge = client
            .query_opt(
                "SELECT id FROM task_dependencies WHERE task_id = depends_on",
                &[],
            )
            .await?;
        assert!(self_edge.is_none());
        assert_eq!(snapshot_tasks(&client).await?, before);
        Ok(())
    })
}

async fn seed_branch(client: &Client, origin_closed: bool) -> Result<()> {
    client
        .execute(
            "UPDATE tasks SET parent_task_id = $1::text::uuid, path_cache = '1.2.4'
             WHERE id = $2::text::uuid",
            &[&CHILD, &BLOCKED_CHILD],
        )
        .await?;
    if origin_closed {
        client
            .execute(
                "UPDATE tasks SET closed_at = updated_at, closed_reason = 'done'
                 WHERE id = $1::text::uuid",
                &[&CHILD],
            )
            .await?;
    }
    Ok(())
}

fn assert_seam_reparent(origin_closed: bool) -> Result<()> {
    with_write_database(async move |client, pool| {
        seed_branch(&client, origin_closed).await?;
        let result = update_task(
            &pool,
            CHILD,
            &TaskPatch {
                parent_task_id: Some(Some(BLOCKER.to_owned())),
                ..TaskPatch::default()
            },
        )
        .await;
        let expected = Updated {
            task_id: CHILD.to_owned(),
            closure_intent: (!origin_closed).then(|| ROOT.to_owned()),
            targets_not_found: Vec::new(),
        };
        assert!(
            matches!(&result, Ok(updated) if updated == &expected),
            "reparent must return {expected:?}: {result:?}"
        );
        let rows = client
            .query(
                "SELECT parent_task_id::text, path_cache FROM tasks
                 WHERE id IN ($1::text::uuid, $2::text::uuid) ORDER BY seq_num",
                &[&CHILD, &BLOCKED_CHILD],
            )
            .await?;
        let paths: Vec<(&str, &str)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
        assert_eq!(paths, [(BLOCKER, "5.2"), (CHILD, "5.2.4")]);
        Ok(())
    })
}

#[test]
fn seam_reparent_open_origin_returns_old_parent_and_rewrites_paths() -> Result<()> {
    assert_seam_reparent(false)
}

#[test]
fn seam_reparent_closed_origin_returns_no_parent_intent() -> Result<()> {
    assert_seam_reparent(true)
}

fn assert_seam_cascade(origin_closed: bool) -> Result<()> {
    with_write_database(async move |client, pool| {
        seed_branch(&client, origin_closed).await?;
        let result = delete_task(
            &pool,
            CHILD,
            DeleteMode {
                cascade: true,
                ..DeleteMode::default()
            },
        )
        .await;
        let expected = Deleted {
            found: true,
            closure_intent: (!origin_closed).then(|| ROOT.to_owned()),
        };
        assert!(
            matches!(&result, Ok(deleted) if deleted == &expected),
            "cascade must return {expected:?}: {result:?}"
        );
        let survivors: Vec<String> = client
            .query(
                "SELECT id::text FROM tasks WHERE id IN ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
                &[&ROOT, &CHILD, &BLOCKED_CHILD],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(survivors, [ROOT]);
        Ok(())
    })
}

#[test]
fn seam_cascade_open_origin_returns_only_the_origins_parent() -> Result<()> {
    assert_seam_cascade(false)
}

#[test]
fn seam_cascade_closed_origin_returns_no_parent_intent() -> Result<()> {
    assert_seam_cascade(true)
}

const MACHINE: &str = "30000000-0000-0000-0000-000000000001";
const CALLER: &str = "40000000-0000-0000-0000-000000000001";
const OWNER: &str = "40000000-0000-0000-0000-000000000002";
const CHECKOUT_FREE_PROJECT: &str = "00000000-0000-0000-0000-000000000002";

async fn seed_policy_sessions(client: &Client, project: &str) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'task-write@example.invalid', 'task write', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}', id FROM owner;
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             VALUES ('{CALLER}', 'caller', '{MACHINE}', 'claude', '{project}', 1),
                    ('{OWNER}', 'owner', '{MACHINE}', 'claude', '{project}', 2)"
        ))
        .await?;
    Ok(())
}

async fn seed_foreign_claim(client: &Client, task: &str) -> Result<()> {
    client
        .execute(
            "UPDATE tasks SET claimed_by_session_id = $1::text::uuid WHERE id = $2::text::uuid",
            &[&OWNER, &task],
        )
        .await?;
    Ok(())
}

struct Checkout(PathBuf);

impl Checkout {
    async fn create(client: &Client, metadata: &str) -> Result<Self> {
        Self::create_for(client, PROJECT, metadata).await
    }

    async fn create_for(client: &Client, project: &str, metadata: &str) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("gobby-task-write-{}", uuid::Uuid::new_v4()));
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

    /// Leaves one project update recovery entry pending, and returns its directory.
    #[cfg(unix)]
    fn pend_recovery(&self) -> Result<PathBuf> {
        let recovery = self.0.join(".gobby/.project-update-recovery");
        fs::create_dir(&recovery)?;
        // Any other mode is refused as RecoveryInvalid before the entries are read.
        fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700))?;
        fs::write(recovery.join("pending.json"), "{}")?;
        Ok(recovery)
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn assert_policy_refusal(
    client: &Client,
    pool: &Pool,
    task: &str,
    expected: Option<ProtectionRefusal>,
) -> Result<()> {
    let before = snapshot_tasks(client).await?;
    let result = protection_refusal(pool, task, CALLER, MACHINE).await;
    assert!(
        matches!(&result, Ok(refusal) if refusal == &expected),
        "policy must return {expected:?}: {result:?}"
    );
    assert_eq!(snapshot_tasks(client).await?, before);
    Ok(())
}

#[test]
fn seam_policy_refuses_foreign_claim() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_policy_sessions(&client, PROJECT).await?;
        let _checkout = Checkout::create(&client, "{}").await?;
        seed_foreign_claim(&client, ROOT).await?;
        assert_policy_refusal(
            &client,
            &pool,
            ROOT,
            Some(ProtectionRefusal::ForeignClaim {
                subject: "task #1".into(),
                owner: OWNER.into(),
            }),
        )
        .await
    })
}

#[test]
fn seam_policy_refuses_protected_labels() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_policy_sessions(&client, PROJECT).await?;
        let _checkout = Checkout::create(
            &client,
            r#"{"task_protection_policy":{"labels":["synthetic-guard"]}}"#,
        )
        .await?;
        client
            .execute(
                r#"UPDATE tasks SET labels = '["synthetic-guard","ordinary"]'::jsonb
                   WHERE id = $1::text::uuid"#,
                &[&ROOT],
            )
            .await?;
        assert_policy_refusal(
            &client,
            &pool,
            ROOT,
            Some(ProtectionRefusal::ProtectedLabels {
                subject: "task #1".into(),
                labels: vec!["synthetic-guard".into()],
            }),
        )
        .await
    })
}

fn assert_subtree_refusal(task: &'static str, subject: &'static str) -> Result<()> {
    with_write_database(async move |client, pool| {
        seed_policy_sessions(&client, PROJECT).await?;
        let _checkout = Checkout::create(
            &client,
            r##"{"task_protection_policy":{"subtree_roots":["#1"]}}"##,
        )
        .await?;
        assert_policy_refusal(
            &client,
            &pool,
            task,
            Some(ProtectionRefusal::SubtreeRoot {
                subject: subject.into(),
            }),
        )
        .await
    })
}

#[test]
fn seam_policy_names_protected_subtree_root() -> Result<()> {
    assert_subtree_refusal(ROOT, "task #1")
}

#[test]
fn seam_policy_names_protected_ancestor() -> Result<()> {
    assert_subtree_refusal(CHILD, "ancestor task #1")
}

async fn assert_policy_unavailable(client: &Client, pool: &Pool) -> Result<()> {
    let before = snapshot_tasks(client).await?;
    let result = protection_refusal(pool, ROOT, CALLER, MACHINE).await;
    assert!(
        matches!(result, Err(WriteError::PolicyUnavailable(_))),
        "unreadable policy must fail closed: {result:?}"
    );
    assert_eq!(snapshot_tasks(client).await?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn seam_policy_refuses_pending_recovery() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_policy_sessions(&client, PROJECT).await?;
        let checkout = Checkout::create(&client, "{}").await?;
        checkout.pend_recovery()?;
        let before = snapshot_tasks(&client).await?;
        assert_pending_recovery(&protection_refusal(&pool, ROOT, CALLER, MACHINE).await);
        assert_eq!(snapshot_tasks(&client).await?, before);
        Ok(())
    })
}

/// CHILD's own project has a readable policy; its parent is FOREIGN, whose project has a
/// recovery entry pending. Returns both checkouts and the recovery directory.
#[cfg(unix)]
async fn seed_ancestor_recovery(client: &Client) -> Result<([Checkout; 2], PathBuf)> {
    let own = Checkout::create(client, "{}").await?;
    let ancestor = Checkout::create_for(client, FOREIGN_PROJECT, "{}").await?;
    let recovery = ancestor.pend_recovery()?;
    client
        .execute(
            "UPDATE tasks SET parent_task_id = $1::text::uuid WHERE id = $2::text::uuid",
            &[&FOREIGN, &CHILD],
        )
        .await?;
    Ok(([own, ancestor], recovery))
}

#[cfg(unix)]
fn assert_pending_recovery<T: std::fmt::Debug>(result: &Result<T, WriteError>) {
    assert!(
        matches!(result, Err(WriteError::PolicyUnavailable(cause)) if cause.contains("PendingRecovery")),
        "a pending recovery must fail closed: {result:?}"
    );
}

#[cfg(unix)]
#[test]
fn seam_policy_refuses_pending_recovery_in_an_ancestors_project() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_policy_sessions(&client, PROJECT).await?;
        let (_checkouts, recovery) = seed_ancestor_recovery(&client).await?;
        let before = snapshot_tasks(&client).await?;
        assert_pending_recovery(&protection_refusal(&pool, CHILD, CALLER, MACHINE).await);
        assert_eq!(snapshot_tasks(&client).await?, before);
        // The recovery entry alone refused: without it the same walk admits the task.
        fs::remove_dir_all(recovery)?;
        assert_policy_refusal(&client, &pool, CHILD, None).await
    })
}

#[cfg(unix)]
#[test]
fn seam_update_refuses_pending_recovery_in_an_ancestors_project() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_policy_sessions(&client, PROJECT).await?;
        client
            .batch_execute(&format!(
                r#"INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
                   VALUES (gen_random_uuid(), 'synthetic-guarded', TRUE,
                     '{{"respect_task_protections": true, "prompts": {{"agent": "Synthetic."}},
                       "workflows": {{"rule_selectors": {{}}}}}}', 'installed');
                   INSERT INTO session_variables (session_id, variables)
                   VALUES ('{CALLER}', '{{"_agent_type": "synthetic-guarded"}}')"#
            ))
            .await?;
        let (_checkouts, recovery) = seed_ancestor_recovery(&client).await?;
        let patch = TaskPatch {
            title: Some("title under pending recovery".into()),
            ..TaskPatch::default()
        };
        let check = UpdateCheck {
            session: Some(CALLER.parse()?),
            ..UpdateCheck::default()
        };
        let before = snapshot_tasks(&client).await?;
        assert_pending_recovery(&update_checked(&pool, CHILD, &patch, &check).await);
        assert_eq!(snapshot_tasks(&client).await?, before);
        // The recovery entry alone refused: without it the same update commits.
        fs::remove_dir_all(recovery)?;
        update_checked(&pool, CHILD, &patch, &check).await?;
        assert_ne!(snapshot_tasks(&client).await?, before);
        Ok(())
    })
}

#[test]
fn seam_policy_refuses_malformed_policy() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_policy_sessions(&client, PROJECT).await?;
        let _checkout = Checkout::create(
            &client,
            r#"{"task_protection_policy":{"foreign_claims":"false"}}"#,
        )
        .await?;
        assert_policy_unavailable(&client, &pool).await
    })
}

#[test]
fn seam_policy_refuses_at_metadata_lock_deadline() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_policy_sessions(&client, PROJECT).await?;
        let checkout = Checkout::create(&client, "{}").await?;
        let _guard = project_metadata::lock(&checkout.0, Duration::ZERO).map_err(|error| {
            anyhow::anyhow!("could not acquire fixture metadata lock: {error:?}")
        })?;
        assert_policy_unavailable(&client, &pool).await
    })
}

async fn seed_checkout_free_task(client: &Client) -> Result<()> {
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, '_global')
             ON CONFLICT (id) DO NOTHING",
            &[&CHECKOUT_FREE_PROJECT],
        )
        .await?;
    seed_policy_sessions(client, CHECKOUT_FREE_PROJECT).await?;
    client
        .execute(
            "UPDATE tasks SET project_id = $1::text::uuid WHERE id = $2::text::uuid",
            &[&CHECKOUT_FREE_PROJECT, &FOREIGN],
        )
        .await?;
    Ok(())
}

#[test]
fn seam_checkout_free_policy_refuses_foreign_claim() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_checkout_free_task(&client).await?;
        seed_foreign_claim(&client, FOREIGN).await?;
        assert_policy_refusal(
            &client,
            &pool,
            FOREIGN,
            Some(ProtectionRefusal::ForeignClaim {
                subject: "task #1".into(),
                owner: OWNER.into(),
            }),
        )
        .await
    })
}

#[test]
fn seam_checkout_free_policy_admits_unclaimed_task() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_checkout_free_task(&client).await?;
        assert_policy_refusal(&client, &pool, FOREIGN, None).await
    })
}

#[test]
fn seam_revoked_fence_refuses_before_any_write() -> Result<()> {
    with_write_database(async |client, pool| {
        let before = snapshot_tasks(&client).await?;
        pool.revoke_fence();
        let result = update_task(
            &pool,
            ROOT,
            &TaskPatch {
                title: Some("title under revoked fence".into()),
                ..TaskPatch::default()
            },
        )
        .await;
        assert!(
            matches!(
                result,
                Err(WriteError::Transaction(TransactionError::Stale(_)))
            ),
            "revoked write must return a stale fence: {result:?}"
        );
        assert_eq!(snapshot_tasks(&client).await?, before);
        Ok(())
    })
}

fn new_task(title: &str) -> NewTask {
    NewTask {
        project_id: PROJECT.into(),
        title: title.into(),
        description: None,
        parent_task_id: None,
        priority: 2,
        task_type: "task".into(),
        labels: None,
        category: None,
        validation_criteria: None,
        implementation_domain: None,
    }
}

#[test]
fn seam_create_allocates_unique_sequences_and_persists_paths() -> Result<()> {
    with_write_database(async |client, pool| {
        let first = NewTask {
            labels: Some(vec![]),
            ..new_task("first")
        };
        let second = new_task("second");
        let (first_id, second_id) =
            tokio::join!(create_task(&pool, &first), create_task(&pool, &second));
        let first_id = first_id?;
        let second_id = second_id?;
        let roots = client
            .query(
                "SELECT id::text, seq_num, path_cache, labels IS NULL FROM tasks
                 WHERE id IN ($1::text::uuid, $2::text::uuid) ORDER BY seq_num",
                &[&first_id, &second_id],
            )
            .await?;
        let sequences: Vec<i32> = roots.iter().map(|row| row.get(1)).collect();
        assert_eq!(sequences, [6, 7]);
        for row in &roots {
            assert_eq!(row.get::<_, String>(2), row.get::<_, i32>(1).to_string());
            assert!(row.get::<_, bool>(3), "empty labels must be SQL NULL");
        }
        let parent = roots
            .iter()
            .find(|row| row.get::<_, &str>(0) == first_id)
            .expect("first create persisted");
        let child_id = create_task(
            &pool,
            &NewTask {
                parent_task_id: Some(first_id.clone()),
                ..new_task("child")
            },
        )
        .await?;
        let child = client
            .query_one(
                "SELECT seq_num, path_cache, parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&child_id],
            )
            .await?;
        assert_eq!(child.get::<_, i32>(0), 8);
        assert_eq!(
            child.get::<_, String>(1),
            format!("{}.8", parent.get::<_, &str>(2))
        );
        assert_eq!(child.get::<_, String>(2), first_id);
        Ok(())
    })
}

#[test]
fn seam_create_refuses_closed_parent_by_sequence_reference() -> Result<()> {
    with_write_database(async |client, pool| {
        seed_branch(&client, true).await?;
        let before = snapshot_tasks(&client).await?;
        let child = NewTask {
            parent_task_id: Some(CHILD.into()),
            ..new_task("blocked child")
        };
        let result = create_task(&pool, &child).await;
        assert!(
            matches!(&result, Err(WriteError::ParentClosed { parent_task_id, parent_ref })
                if parent_task_id == CHILD && parent_ref == "#2"),
            "closed parent must be identified by #2: {result:?}"
        );
        assert_eq!(snapshot_tasks(&client).await?, before);
        Ok(())
    })
}

#[test]
fn seam_create_refuses_invalid_fields_and_out_of_range_priority() -> Result<()> {
    with_write_database(async |client, pool| {
        let before = snapshot_tasks(&client).await?;
        for (task, expected) in [
            (
                NewTask {
                    category: Some("unknown".into()),
                    ..new_task("bad category")
                },
                "Invalid category 'unknown'. Expected one of: code, config, docs, manual, planning, refactor, research, test.",
            ),
            (
                NewTask {
                    task_type: "unknown".into(),
                    ..new_task("bad type")
                },
                "Invalid task_type 'unknown'. Expected one of: task, bug, feature, epic, chore, refactor, simple_fix, research_spike, architecture_doc, prd_doc.",
            ),
            (
                NewTask {
                    implementation_domain: Some("unknown".into()),
                    ..new_task("bad domain")
                },
                "Invalid implementation_domain 'unknown'. Expected one of: backend, frontend, fullstack.",
            ),
        ] {
            let result = create_task(&pool, &task).await;
            assert!(
                matches!(&result, Err(WriteError::Invalid(message)) if message == expected),
                "expected {expected:?}: {result:?}"
            );
        }
        let result = create_task(
            &pool,
            &NewTask {
                priority: i64::from(i32::MAX) + 1,
                ..new_task("bad priority")
            },
        )
        .await;
        assert!(
            matches!(&result, Err(WriteError::Transaction(TransactionError::Server(error)))
                if error.code() == Some(&tokio_postgres::error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE)),
            "the priority column must reject overflow: {result:?}"
        );
        assert_eq!(snapshot_tasks(&client).await?, before);
        Ok(())
    })
}
