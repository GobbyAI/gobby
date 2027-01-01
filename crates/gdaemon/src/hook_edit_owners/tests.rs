use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::park::{self, Phase};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use tokio_postgres::IsolationLevel;
use uuid::Uuid;

use super::{EditReservationError, HookEditOwner, HookEditScope};

mod checkout_lock;
mod lock_order;

const PROJECT: Uuid = Uuid::from_u128(20501);
const OTHER_PROJECT: Uuid = Uuid::from_u128(20502);
const HUB: Uuid = Uuid::from_u128(20503);
const NODE: Uuid = Uuid::from_u128(20504);
const SESSION: Uuid = Uuid::from_u128(20505);
const SIBLING: Uuid = Uuid::from_u128(20506);
const TASK: Uuid = Uuid::from_u128(20507);
const OTHER_TASK: Uuid = Uuid::from_u128(20508);
const CALLS: &str = "worktree_shell_calls";
const OVERLAPS: &str = "worktree_shell_overlaps";
/// More than the claim budget, and less than any other limit on the mutation's path.
const PAST_THE_CLAIM_BUDGET: Duration = Duration::from_secs(1);

struct UnavailableNode;

impl NodeCheckoutBackend for UnavailableNode {
    fn read(&mut self, machine: Uuid, _request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        assert_eq!(machine, NODE);
        Err(NodeReadError::TransportClosed)
    }
}

struct Fixture {
    pool: Arc<Pool>,
    _database: RunDatabase,
    _root: tempfile::TempDir,
    primary: PathBuf,
    worktree: PathBuf,
}

fn git(root: &Path, args: &[&str]) -> Result<()> {
    let status = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
        ])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()?;
    ensure!(
        status.status.success(),
        "fixture git failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    Ok(())
}

fn checkout_marker(root: &Path) -> Result<()> {
    fs::create_dir_all(root.join(".gobby"))?;
    fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    Ok(())
}

impl Fixture {
    async fn new() -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-hook-edit-owners-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        let primary = path.join("primary");
        let worktree = path.join("linked");
        fs::create_dir(&primary)?;
        git(&primary, &["init", "-b", "main"])?;
        git(&primary, &["commit", "--allow-empty", "-m", "fixture base"])?;
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-b",
                "topic",
                worktree.to_str().context("fixture path")?,
            ],
        )?;
        checkout_marker(&primary)?;
        checkout_marker(&worktree)?;
        let client = pool.get().await?;
        client.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                 ('00000000-0000-0000-0000-000000000001', 'edit-owner@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, owner_user_id) VALUES
                 ('{HUB}', '00000000-0000-0000-0000-000000000001'),
                 ('{NODE}', '00000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'edits'), ('{OTHER_PROJECT}', 'foreign');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                 ('{SESSION}', 'edit-owner', '{HUB}', 'codex', '{PROJECT}', 1, 'active'),
                 ('{SIBLING}', 'edit-sibling', '{HUB}', 'codex', '{PROJECT}', 2, 'active');
             INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id) VALUES
                 ('{TASK}', '{PROJECT}', 1, 'Owner claim', '{SESSION}'),
                 ('{OTHER_TASK}', '{PROJECT}', 2, 'Sibling claim', '{SESSION}');"
        )).await?;
        client
            .execute(
                "UPDATE sessions SET workspace_path = $2 WHERE id = $1",
                &[&SESSION, &worktree.to_str().context("fixture path")?],
            )
            .await?;
        // Register the checkout independently so tests can change the session machine.
        client.execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, status)
             VALUES (gen_random_uuid(), $1, $2, 'topic', $3, 'active')",
            &[&PROJECT, &HUB, &worktree.to_str().context("fixture path")?],
        ).await?;
        drop(client);
        Ok(Self {
            pool,
            _database: database,
            _root: root,
            primary,
            worktree,
        })
    }

    fn scope(&self) -> HookEditScope {
        HookEditScope {
            session: SESSION,
            project: PROJECT,
            machine: HUB,
            epoch: EpochScope::Local,
            deadline: Instant::now() + Duration::from_secs(15),
        }
    }

    fn root(&self) -> &str {
        self.worktree.to_str().expect("UTF-8 fixture checkout")
    }

    async fn seed(&self, session: Uuid, variables: &Value) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                &[&session, variables],
            )
            .await?;
        Ok(())
    }

    async fn variables(&self, session: Uuid) -> Result<Value> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&session],
            )
            .await?;
        Ok(row.map_or_else(|| json!({}), |row| row.get(0)))
    }
}

fn event(kind: HookEventType, cwd: &Path, execution: Option<&str>, data: Value) -> HookEvent {
    let mut hook = HookEvent {
        event_type: kind,
        source: SessionSource::Codex,
        session_id: "edit-owner".into(),
        timestamp: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(120),
        data: data.as_object().expect("object fixture").clone(),
        machine_id: Some(NODE.to_string()),
        cwd: Some(cwd.to_str().expect("UTF-8 fixture checkout").to_owned()),
        user_id: None,
        project_id: Some(OTHER_PROJECT.to_string()),
        task_id: None,
        workflow_id: None,
        metadata: Map::from_iter([("_platform_session_id".into(), json!(SIBLING))]),
        lifecycle: Default::default(),
    };
    hook.lifecycle.request_id = execution.map(str::to_owned);
    hook
}

fn legacy_edit(kind: HookEventType, root: &Path, call: &str, file: &str) -> HookEvent {
    event(
        kind,
        root,
        Some(call),
        json!({"tool_name": "Edit", "tool_input": {"file_path": file}}),
    )
}

fn home_relative_override(path: &Path) -> Result<String> {
    let home = std::env::home_dir()
        .context("test process home")?
        .canonicalize()?;
    let mut override_path = std::path::PathBuf::from("~");
    for _ in home.strip_prefix("/")?.components() {
        override_path.push("..");
    }
    override_path.push(path.strip_prefix("/")?);
    override_path
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("fixture path is not UTF-8"))
}

fn call_entry(root: &str) -> Value {
    json!({
        "root": root,
        "started_at": OffsetDateTime::now_utc().unix_timestamp(),
        "attributable": true,
        "overlapped": false,
        "dirty": {},
        "task_started_at": null
    })
}

#[tokio::test]
async fn reservation_registers_only_admitted_worktree_edits_and_marks_overlap() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let root = fixture.root();
    let key = format!("edit:request:{root}");
    fixture
        .seed(SIBLING, &json!({(CALLS): {"shell": call_entry(root)}}))
        .await?;

    let legacy = legacy_edit(
        HookEventType::BeforeTool,
        &fixture.worktree,
        "request",
        "one.rs",
    );
    for hook in [
        event(
            HookEventType::BeforeTool,
            &fixture.worktree,
            None,
            json!({"tool_name": "Edit", "tool_input": {"path": "one.rs"}}),
        ),
        event(
            HookEventType::BeforeTool,
            &fixture.worktree,
            Some("not-an-edit"),
            json!({"tool_name": "Read"}),
        ),
        event(
            HookEventType::BeforeTool,
            &fixture.worktree,
            Some("empty-paths"),
            json!({"tool_name": "Edit"}),
        ),
        event(
            HookEventType::BeforeTool,
            &fixture.worktree,
            Some("shell"),
            json!({"tool_name": "Bash", "canonical_tool_kind": "write", "canonical_repo_mutation": true, "canonical_edit_file_paths": ["one.rs"]}),
        ),
        legacy_edit(
            HookEventType::BeforeTool,
            &fixture.primary,
            "unregistered",
            "one.rs",
        ),
    ] {
        owner.reserve_edit_path(fixture.scope(), &hook).await?;
    }
    assert!(fixture.variables(SESSION).await?[CALLS].is_null());

    owner.reserve_edit_path(fixture.scope(), &legacy).await?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(
        stored[CALLS][&key]["root"], root,
        "reserve the normalized legacy edit in its registered checkout"
    );
    assert_eq!(stored[CALLS][&key]["attributable"], false);
    assert_eq!(stored[CALLS][&key]["overlapped"], true);
    assert_eq!(
        fixture.variables(SIBLING).await?[CALLS]["shell"]["overlapped"],
        true
    );

    let mut canonical = legacy.clone();
    canonical.data.extend(Map::from_iter([
        ("verification_execution_id".into(), json!("verified")),
        ("canonical_tool_kind".into(), json!("write")),
        ("canonical_repo_mutation".into(), json!(true)),
        (
            "canonical_edit_file_paths".into(),
            json!(["one.rs", "two.rs", "one.rs", false]),
        ),
    ]));
    owner.reserve_edit_path(fixture.scope(), &canonical).await?;
    owner.reserve_edit_path(fixture.scope(), &canonical).await?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(stored[CALLS].as_object().context("call ledger")?.len(), 2);
    assert_eq!(stored[CALLS][format!("edit:verified:{root}")]["root"], root);

    let scope = HookEditScope {
        project: OTHER_PROJECT,
        ..fixture.scope()
    };
    assert!(owner.reserve_edit_path(scope, &legacy).await.is_err());
    assert_eq!(fixture.variables(SESSION).await?, stored);

    let mut claimed = stored;
    claimed["claimed_tasks"] = json!({(TASK.to_string()): "#1", (OTHER_TASK.to_string()): "#2"});
    claimed["task_selection_history"] =
        json!([{"epoch": "1970-01-01T00:01:40.000000", "task_id": TASK}]);
    claimed["task_live_edit_starts"] = json!({(OTHER_TASK.to_string()): {(root): {"one.rs": 110}}});
    fixture.seed(SESSION, &claimed).await?;
    let hook = event(
        HookEventType::BeforeTool,
        &fixture.primary,
        Some("tilde"),
        json!({"tool_name": "Edit", "tool_input": {
            "file_path": "one.rs", "workdir": home_relative_override(&fixture.worktree)?
        }}),
    );
    let conflict = owner.reserve_edit_path(fixture.scope(), &hook).await;
    assert!(
        matches!(conflict, Err(EditReservationError::Refused(reason)) if reason.contains("#2"))
    );
    assert_eq!(fixture.variables(SESSION).await?[CALLS], claimed[CALLS]);
    Ok(())
}

#[tokio::test]
async fn reservation_refuses_foreign_or_unproven_sequencer_paths() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let mut hook = event(
        HookEventType::BeforeTool,
        &fixture.worktree,
        Some("sequencer"),
        json!({"tool_name": "Bash", "canonical_git_sequencer_scope_paths": ["inside.rs"]}),
    );
    owner.reserve_edit_path(fixture.scope(), &hook).await?;
    assert!(fixture.variables(SESSION).await?[CALLS].is_null());
    hook.data.insert(
        "canonical_git_sequencer_scope_paths".into(),
        json!([fixture.primary.join("outside.rs")]),
    );
    let refusal = owner.reserve_edit_path(fixture.scope(), &hook).await;
    assert!(
        matches!(refusal, Err(EditReservationError::Refused(reason)) if reason.contains("own checkout")),
        "an out-of-checkout sequencer target must block"
    );

    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET machine_id = $2 WHERE id = $1",
            &[&SESSION, &NODE],
        )
        .await?;
    hook.data.insert(
        "canonical_git_sequencer_scope_paths".into(),
        json!(["inside.rs"]),
    );
    let scope = HookEditScope {
        machine: NODE,
        epoch: EpochScope::Remote(NODE),
        ..fixture.scope()
    };
    let refusal = owner.reserve_edit_path(scope, &hook).await;
    assert!(
        matches!(refusal, Err(EditReservationError::Refused(reason)) if reason.contains("own checkout")),
        "an unavailable node must not use the local checkout as proof"
    );
    assert!(fixture.variables(SESSION).await?[CALLS].is_null());
    Ok(())
}

#[tokio::test]
async fn release_settles_only_the_requested_edit_in_the_admitted_session() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let root = fixture.root();
    let own = format!("edit:call:{root}");
    let other = format!("edit:call-else:{root}");
    let retry = format!("edit:reject:{root}");
    let malformed = "edit:call:missing-root";
    let state = json!({(CALLS): {
        (&own): call_entry(root), (&other): call_entry(root), (&retry): call_entry(root),
        (malformed): {"started_at": 1},
    }});
    fixture.seed(SESSION, &state).await?;
    fixture
        .seed(SIBLING, &json!({(CALLS): {(&own): call_entry(root)}}))
        .await?;
    let no_id = event(
        HookEventType::AfterTool,
        &fixture.worktree,
        None,
        json!({"tool_name": "Edit"}),
    );
    owner
        .release_worktree_edit_calls(fixture.scope(), &no_id)
        .await?;
    assert_eq!(fixture.variables(SESSION).await?, state);

    let mut post = legacy_edit(
        HookEventType::AfterTool,
        &fixture.worktree,
        "not-current",
        "one.rs",
    );
    post.data
        .insert("verification_execution_id".into(), json!("call"));
    post.metadata.insert("is_failure".into(), json!(true));
    owner
        .release_worktree_edit_calls(fixture.scope(), &post)
        .await?;
    let once = fixture.variables(SESSION).await?;
    assert!(
        once[CALLS].get(&own).is_none(),
        "release the exact completed call even after failure"
    );
    assert!(once[CALLS].get(&other).is_some());
    assert!(once[CALLS].get(malformed).is_some());
    owner
        .release_worktree_edit_calls(fixture.scope(), &post)
        .await?;
    assert_eq!(fixture.variables(SESSION).await?, once);
    assert!(fixture.variables(SIBLING).await?[CALLS].get(&own).is_some());
    assert_eq!(
        fixture.variables(SIBLING).await?[CALLS][&own]["overlapped"],
        true
    );

    let rejected = legacy_edit(
        HookEventType::BeforeTool,
        &fixture.worktree,
        "reject",
        "one.rs",
    );
    owner.release_edit_path(fixture.scope(), &rejected).await?;
    assert!(
        fixture.variables(SESSION).await?[CALLS]
            .get(&retry)
            .is_none()
    );
    assert!(
        fixture.variables(SESSION).await?[CALLS]
            .get(&other)
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn mutation_records_frozen_task_and_deduplicates_index_notifications() -> Result<()> {
    let fixture = Fixture::new().await?;
    let notifications = Mutex::new(Vec::new());
    let notify = |project, root: &str, path: &str| {
        notifications
            .lock()
            .unwrap()
            .push((project, root.to_owned(), path.to_owned()));
    };
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, Some(&notify));
    let root = fixture.root();
    let task = TASK.to_string();
    let other = OTHER_TASK.to_string();
    fs::write(fixture.worktree.join("one.rs"), b"one")?;
    fs::write(fixture.worktree.join("two.rs"), b"two")?;
    fixture.seed(SESSION, &json!({
        "claimed_tasks": {(&task): true, (&other): true},
        "task_tool_bindings": {"codex:call": {"started_at": 100, "task_id": task, "checkout_tasks": {(root): task}}},
        "task_edited_file_times": {(&task): {"one.rs": 150}},
        "task_edited_checkout_times": {(&task): {(root): {"one.rs": 150}}},
        (OVERLAPS): {(root): ["one.rs", "foreign.rs"]}
    })).await?;
    let hook = event(
        HookEventType::AfterTool,
        &fixture.primary,
        Some("call"),
        json!({
            "tool_name": "Edit", "canonical_structured_mutation": true,
            "canonical_edit_file_paths": ["one.rs", "one.rs", false, "", "two.rs"],
            "tool_input": {"file_path": "ignore.rs", "cwd": home_relative_override(&fixture.worktree)?}
        }),
    );
    owner
        .record_file_mutation(fixture.scope(), &hook, true)
        .await?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(
        stored["session_edited_files"],
        json!(["one.rs", "two.rs"]),
        "record canonical mutation paths in first-seen order"
    );
    assert_eq!(stored["session_dirty_files"], json!(["one.rs", "two.rs"]));
    assert_eq!(
        stored["session_dirty_file_checkouts"][root],
        json!(["one.rs", "two.rs"])
    );
    assert_eq!(
        stored["task_edited_files"][&task],
        json!(["one.rs", "two.rs"])
    );
    assert_eq!(
        stored["task_edited_file_checkouts"][&task][root],
        json!(["one.rs", "two.rs"])
    );
    assert_eq!(
        stored["task_edited_file_times"][&task]["one.rs"].as_f64(),
        Some(150.0)
    );
    assert_eq!(
        stored["task_edited_checkout_times"][&task][root]["two.rs"].as_f64(),
        Some(120.0)
    );
    // `one.rs` has a newer recorded edit, so this older one leaves its hash alone.
    assert_eq!(
        stored["task_edited_checkout_hashes"][&task][root],
        json!({"two.rs": gobby_sessions::git_blob_sha1(b"two")})
    );
    assert_eq!(
        stored["task_live_edit_starts"][&task][root],
        json!({"one.rs": 120.0, "two.rs": 120.0})
    );
    assert_eq!(
        stored["task_edited_file_checkouts_history"][&task][root],
        json!(["one.rs", "two.rs"])
    );
    assert!(
        stored["task_edited_file_checkouts_history_started_at"]
            .as_f64()
            .is_some_and(|started| started > 0.0)
    );
    assert_eq!(stored[OVERLAPS][root], json!(["foreign.rs"]));
    assert!(stored["task_edited_files"].get(&other).is_none());
    assert_eq!(fixture.variables(SIBLING).await?, json!({}));
    assert_eq!(
        *notifications.lock().unwrap(),
        [
            (PROJECT, root.to_owned(), "one.rs".to_owned()),
            (PROJECT, root.to_owned(), "two.rs".to_owned()),
        ]
    );
    let had_edits: bool = fixture
        .pool
        .get()
        .await?
        .query_one("SELECT had_edits FROM sessions WHERE id = $1", &[&SESSION])
        .await?
        .get(0);
    assert!(had_edits);
    Ok(())
}

#[tokio::test]
async fn mutation_does_not_notify_index_when_locked_admission_is_refused() -> Result<()> {
    let fixture = Fixture::new().await?;
    let notifications = Mutex::new(Vec::new());
    let notify = |project, root: &str, path: &str| {
        notifications
            .lock()
            .unwrap()
            .push((project, root.to_owned(), path.to_owned()));
    };
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, Some(&notify));
    let hook = legacy_edit(
        HookEventType::AfterTool,
        &fixture.worktree,
        "call",
        "one.rs",
    );
    fs::write(fixture.worktree.join("one.rs"), b"one")?;

    let lock = SessionVariableMutation {
        session_id: SESSION,
    };
    let (held, acquired) = tokio::sync::oneshot::channel();
    let invalidate = fixture
        .pool
        .transaction(Some(&lock), async |tx| -> Result<()> {
            held.send(())
                .map_err(|_| anyhow::anyhow!("mutation fixture stopped before admission"))?;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = tx
                        .query_one(
                            "SELECT EXISTS (
                         SELECT 1 FROM pg_locks locks
                         WHERE NOT locks.granted AND locks.locktype = 'advisory'
                           AND pg_backend_pid() = ANY(pg_blocking_pids(locks.pid))
                     )",
                            &[],
                        )
                        .await?
                        .get(0);
                    if waiting {
                        return Ok::<_, gobby_core::postgres_pool::TransactionError>(());
                    }
                }
            })
            .await??;
            tx.execute(
                "UPDATE sessions SET machine_id = $2 WHERE id = $1",
                &[&SESSION, &NODE],
            )
            .await?;
            Ok(())
        });
    let mutation = async {
        acquired.await?;
        owner
            .record_file_mutation(fixture.scope(), &hook, false)
            .await
    };
    let (invalidated, result) = tokio::join!(invalidate, mutation);
    invalidated?;
    assert!(result.is_err_and(|error| error.to_string().contains("does not match admission")));
    assert!(
        notifications.lock().unwrap().is_empty(),
        "refused scope must publish no index changes"
    );
    assert_eq!(fixture.variables(SESSION).await?, json!({}));
    Ok(())
}

#[tokio::test]
async fn mutation_keeps_unbound_legacy_edits_and_skips_shell_overlap_and_landed_paths() -> Result<()>
{
    let fixture = Fixture::new().await?;
    let root = fixture.root();
    let task = TASK.to_string();
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    fs::write(fixture.worktree.join("legacy.rs"), b"legacy")?;
    let legacy = legacy_edit(
        HookEventType::AfterTool,
        &fixture.worktree,
        "missing-binding",
        "legacy.rs",
    );
    owner
        .record_file_mutation(fixture.scope(), &legacy, false)
        .await?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(
        stored["session_unclaimed_edits"][root]["legacy.rs"]["edited_at"].as_f64(),
        Some(120.0),
        "a successful edit without tool-start proof remains session-owned"
    );
    assert_eq!(
        stored["session_unclaimed_edits"][root]["legacy.rs"]["digest"],
        json!(gobby_sessions::git_blob_sha1(b"legacy"))
    );
    assert!(stored.get("task_edited_files").is_none());

    let no_paths = event(
        HookEventType::AfterTool,
        &fixture.worktree,
        Some("empty"),
        json!({"tool_name": "Edit", "canonical_structured_mutation": true, "canonical_file_paths": []}),
    );
    owner
        .record_file_mutation(fixture.scope(), &no_paths, true)
        .await?;
    assert_eq!(fixture.variables(SESSION).await?, stored);
    let mut pending = legacy.clone();
    pending
        .data
        .insert("_verification_pending".into(), json!(true));
    owner
        .record_file_mutation(fixture.scope(), &pending, false)
        .await?;
    let mut failed = legacy.clone();
    failed.metadata.insert("is_failure".into(), json!(true));
    owner
        .record_file_mutation(fixture.scope(), &failed, false)
        .await?;
    assert_eq!(fixture.variables(SESSION).await?, stored);

    fs::write(fixture.worktree.join("landed.rs"), b"landed")?;
    git(&fixture.worktree, &["add", "landed.rs"])?;
    git(&fixture.worktree, &["commit", "-m", "landed after event"])?;
    fs::write(fixture.worktree.join("ours.rs"), b"ours")?;
    fixture.seed(SESSION, &json!({
        "claimed_tasks": {(&task): true},
        "task_tool_bindings": {"codex:shell": {"started_at": 100, "task_id": task}},
        "task_selection_history": [{"epoch": "1970-01-01T00:01:40.000000", "task_id": task}],
        (OVERLAPS): {(root): ["overlap.rs"]}
    })).await?;
    let shell = event(
        HookEventType::AfterTool,
        &fixture.worktree,
        Some("shell"),
        json!({
            "tool_name": "Bash", "canonical_file_paths": ["overlap.rs", "landed.rs", "ours.rs"],
        }),
    );
    owner
        .record_file_mutation(fixture.scope(), &shell, true)
        .await?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(stored["task_edited_files"][&task], json!(["ours.rs"]));
    assert_eq!(stored[OVERLAPS][root], json!(["overlap.rs"]));
    Ok(())
}

/// A release that commits before the retry leaves unchanged paths unclaimed, including
/// the path committed after the edit's original event time.
#[tokio::test]
async fn mutation_after_a_claim_release_during_the_wait_keeps_every_path_unclaimed() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root();
    let task = TASK.to_string();
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    fs::write(fixture.worktree.join("landed.rs"), b"landed")?;
    git(&fixture.worktree, &["add", "landed.rs"])?;
    git(&fixture.worktree, &["commit", "-m", "landed after event"])?;
    fs::write(fixture.worktree.join("ours.rs"), b"ours")?;
    fixture
        .seed(
            SESSION,
            &json!({
                "claimed_tasks": {(&task): true},
                "task_tool_bindings": {"codex:call": {
                    "started_at": 100, "task_id": task, "checkout_tasks": {(root): task}
                }},
            }),
        )
        .await?;
    let hook = event(
        HookEventType::AfterTool,
        &fixture.worktree,
        Some("call"),
        json!({
            "tool_name": "Edit", "canonical_structured_mutation": true,
            "canonical_edit_file_paths": ["landed.rs", "ours.rs"],
        }),
    );
    let mut client = fixture.pool.get().await?;
    let release = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()
        .await?;
    let released = release
        .execute(
            "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = $1",
            &[&TASK],
        )
        .await?;
    assert_eq!(released, 1);

    let (reran, result) = tokio::time::timeout(
        Duration::from_secs(10),
        super::pause::while_parked(
            super::pause::Point::Rerun,
            owner.record_file_mutation(fixture.scope(), &hook, true),
            async { Ok(release.commit().await?) },
        ),
    )
    .await
    .context("the mutation waited for the release")??;
    assert!(reran, "the release must commit between the two attempts");
    result?;
    let stored = fixture.variables(SESSION).await?;
    for ledger in [
        "task_edited_files",
        "task_edited_file_times",
        "task_live_edit_starts",
        "task_edited_file_checkouts",
        "task_edited_file_checkouts_history",
        "task_edited_checkout_hashes",
        "task_edited_checkout_times",
    ] {
        assert!(stored[ledger][&task].is_null(), "{ledger}: {stored}");
    }
    assert_eq!(
        stored["session_unclaimed_edits"][root],
        json!({
            "landed.rs": {"digest": gobby_sessions::git_blob_sha1(b"landed"), "edited_at": 120.0},
            "ours.rs": {"digest": gobby_sessions::git_blob_sha1(b"ours"), "edited_at": 120.0},
        })
    );
    Ok(())
}

/// `SESSION`, claiming `TASK` for the fixture checkout, has edited `ours.rs` in a structured call.
async fn claimed_edit(fixture: &Fixture) -> Result<HookEvent> {
    let root = fixture.root();
    let task = TASK.to_string();
    fs::write(fixture.worktree.join("ours.rs"), b"ours")?;
    fixture
        .seed(
            SESSION,
            &json!({
                "claimed_tasks": {(&task): true},
                "task_tool_bindings": {"codex:call": {
                    "started_at": 100, "task_id": task, "checkout_tasks": {(root): task}
                }},
            }),
        )
        .await?;
    Ok(event(
        HookEventType::AfterTool,
        &fixture.worktree,
        Some("call"),
        json!({
            "tool_name": "Edit", "canonical_structured_mutation": true,
            "canonical_edit_file_paths": ["ours.rs"],
        }),
    ))
}

async fn history_edit(fixture: &Fixture) -> Result<HookEvent> {
    let hook = claimed_edit(fixture).await?;
    let task = TASK.to_string();
    let mut variables = fixture.variables(SESSION).await?;
    variables["task_selection_history"] =
        json!([{"epoch": "1970-01-01T00:01:40.000000", "task_id": task}]);
    fixture.seed(SESSION, &variables).await?;
    Ok(hook)
}

#[tokio::test]
async fn git_history_wait_does_not_hold_a_pool_connection() -> Result<()> {
    let fixture = Fixture::new().await?;
    let hook = history_edit(&fixture).await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);

    let (parked, result) = tokio::time::timeout(
        Duration::from_secs(10),
        super::pause::while_parked(
            super::pause::Point::HistoryRead,
            owner.record_file_mutation(fixture.scope(), &hook, true),
            async {
                let pool = fixture.pool.status();
                assert_eq!(
                    pool.size - pool.available,
                    0,
                    "pool slots held during Git history"
                );
                Ok(())
            },
        ),
    )
    .await
    .context("the attribution must answer within its delivery envelope")??;
    assert!(parked, "the new path must be checked against Git history");
    result?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(
        stored["task_edited_files"][TASK.to_string()],
        json!(["ours.rs"])
    );
    Ok(())
}

#[tokio::test]
async fn changed_content_during_git_history_is_not_credited() -> Result<()> {
    let fixture = Fixture::new().await?;
    let hook = history_edit(&fixture).await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let (parked, result) = tokio::time::timeout(
        Duration::from_secs(10),
        super::pause::while_parked(
            super::pause::Point::HistoryRead,
            owner.record_file_mutation(fixture.scope(), &hook, true),
            async { Ok(fs::write(fixture.worktree.join("ours.rs"), b"later edit")?) },
        ),
    )
    .await
    .context("the attribution must answer within its delivery envelope")??;
    assert!(parked, "the file must change after the unlocked snapshot");
    result?;
    let stored = fixture.variables(SESSION).await?;
    assert!(stored["task_edited_files"][TASK.to_string()].is_null());
    Ok(())
}

/// A binding credits the same task whether it holds its checkout map or refers to a shared one
/// (#27758). A reference without its map credits nobody.
#[test]
fn a_shared_checkout_map_answers_like_an_inline_one() {
    let map = json!({"/owned": "owned", "/free": null, "/lost": "released"});
    let state = |checkouts: Value| {
        json!({
            "claimed_tasks": {"owned": {}, "selected": {}},
            "task_selection_history": [
                {"epoch": "1970-01-01T00:01:40.000000", "task_id": "selected"}
            ],
            "task_tool_bindings": {"codex:call": {
                "started_at": 120.0, "task_id": "released", "checkout_tasks": checkouts,
            }},
            "task_tool_checkout_maps": {"map": map},
        })
    };
    let hook = event(
        HookEventType::AfterTool,
        Path::new("/owned"),
        Some("call"),
        json!({"tool_name": "Edit"}),
    );
    for (form, checkouts) in [("inline", map.clone()), ("shared", json!("map"))] {
        let variables = state(checkouts);
        let variables = variables.as_object().expect("session variables");
        for (root, task) in [
            ("/owned", Some("owned")),
            ("/free", None),
            ("/lost", None),
            ("/unregistered", Some("selected")),
        ] {
            assert_eq!(
                super::ledger::checkout_task(variables, root, 120.0),
                task,
                "{form} {root}"
            );
        }
        assert_eq!(
            super::ledger::tool_start(variables, &hook),
            Some(120.0),
            "{form}"
        );
    }
    let dangling = state(json!("gone"));
    let dangling = dangling.as_object().expect("session variables");
    for root in ["/owned", "/unregistered"] {
        assert_eq!(super::ledger::checkout_task(dangling, root, 120.0), None);
    }
    assert_eq!(super::ledger::tool_start(dangling, &hook), None);
}

#[tokio::test]
async fn a_claim_locked_past_the_first_wait_keeps_the_structured_edit() -> Result<()> {
    let fixture = Fixture::new().await?;
    let hook = claimed_edit(&fixture).await?;
    let task = TASK.to_string();
    let mut variables = fixture.variables(SESSION).await?;
    variables["task_selection_history"] =
        json!([{"epoch": "1970-01-01T00:01:40.000000", "task_id": task}]);
    fixture.seed(SESSION, &variables).await?;
    let variables = fixture.variables(SESSION).await?;
    let variables = variables.as_object().context("session variables")?;
    assert_eq!(
        super::ledger::checkout_task(variables, fixture.root(), 120.0),
        Some(task.as_str())
    );
    let current = fixture
        .pool
        .read_snapshot(async |tx| super::claim_is_current(tx, SESSION, PROJECT, &task).await)
        .await?;
    assert!(
        current,
        "the product claim reader recognizes the seeded claim"
    );

    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let mut holder = fixture.pool.get().await?;
    let locked = holder.build_transaction().start().await?;
    assert!(
        locked
            .query_opt("SELECT id FROM tasks WHERE id = $1 FOR UPDATE", &[&TASK])
            .await?
            .is_some(),
        "the row lock must cover the seeded task"
    );

    let (reran, result) = tokio::time::timeout(
        Duration::from_secs(10),
        super::pause::while_parked(
            super::pause::Point::Rerun,
            owner.record_file_mutation(fixture.scope(), &hook, true),
            async { Ok(locked.commit().await?) },
        ),
    )
    .await
    .context("the attribution must answer within its delivery envelope")??;
    result?;

    let stored = fixture.variables(SESSION).await?;
    let root = fixture.root();
    assert!(
        stored["session_unclaimed_edits"][root]["ours.rs"].is_null(),
        "the claimed edit was downgraded: {}",
        stored["session_unclaimed_edits"][root]
    );
    assert!(reran, "the lock was held through the first transaction");
    assert_eq!(stored["task_edited_files"][&task], json!(["ours.rs"]));

    let later = legacy_edit(
        HookEventType::BeforeTool,
        &fixture.worktree,
        "next-edit",
        "ours.rs",
    );
    owner.reserve_edit_path(fixture.scope(), &later).await?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(
        stored[CALLS][format!("edit:next-edit:{root}")]["root"],
        root
    );
    Ok(())
}

#[tokio::test]
async fn a_persistent_claim_lock_leaves_the_structured_edit_unsettled() -> Result<()> {
    let fixture = Fixture::new().await?;
    let hook = claimed_edit(&fixture).await?;
    let task = TASK.to_string();
    let before = fixture.variables(SESSION).await?;
    let current = fixture
        .pool
        .read_snapshot(async |tx| super::claim_is_current(tx, SESSION, PROJECT, &task).await)
        .await?;
    assert!(
        current,
        "the product claim reader recognizes the seeded claim"
    );

    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let mut holder = fixture.pool.get().await?;
    let locked = holder.build_transaction().start().await?;
    let row = locked
        .query_one(
            "SELECT claimed_by_session_id FROM tasks WHERE id = $1 FOR UPDATE",
            &[&TASK],
        )
        .await?;
    assert_eq!(row.get::<_, Option<Uuid>>(0), Some(SESSION));

    let scope = HookEditScope {
        deadline: Instant::now() + Duration::from_secs(3),
        ..fixture.scope()
    };
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        owner.record_file_mutation(scope, &hook, true),
    )
    .await
    .context("contention must not extend hook delivery")?;
    locked.rollback().await?;

    let stored = fixture.variables(SESSION).await?;
    assert_eq!(
        stored["session_unclaimed_edits"],
        before["session_unclaimed_edits"]
    );
    assert_eq!(
        stored["task_edited_files"][&task],
        before["task_edited_files"][&task]
    );
    let error = result.expect_err("a persistent lock must be reported to AfterTool");
    assert!(
        error.is::<super::ClaimSpent>(),
        "unexpected error: {error:#}"
    );

    let later = legacy_edit(
        HookEventType::BeforeTool,
        &fixture.worktree,
        "next-edit",
        "ours.rs",
    );
    owner.reserve_edit_path(fixture.scope(), &later).await?;
    let stored = fixture.variables(SESSION).await?;
    let root = fixture.root();
    assert_eq!(
        stored[CALLS][format!("edit:next-edit:{root}")]["root"],
        root
    );
    Ok(())
}

/// The edit of [`claimed_edit`] is recorded for the session and gives the task nothing.
fn assert_path_unclaimed(stored: &Value, root: &str) {
    let task = TASK.to_string();
    assert!(
        stored["task_edited_files"][&task].is_null(),
        "{}",
        stored["task_edited_files"]
    );
    assert_eq!(
        stored["session_unclaimed_edits"][root],
        json!({
            "ours.rs": {"digest": gobby_sessions::git_blob_sha1(b"ours"), "edited_at": 120.0},
        })
    );
}

/// Runs `record` with its claim scope parked after `phase`'s round trip until the claim budget is
/// spent, so the try refuses at its next deadline check with nothing in flight. Answers whether
/// the scope parked, and the mutation's result.
async fn record_parked_at<E>(
    phase: Phase,
    record: impl Future<Output = std::result::Result<(), E>>,
) -> Result<(bool, std::result::Result<(), E>)> {
    let (gate, park::Handle { parked, release }) = park::arm(phase);
    let drive = async {
        let reached = parked.await.is_ok();
        if reached {
            tokio::time::sleep(PAST_THE_CLAIM_BUDGET).await;
        }
        drop(release);
        reached
    };
    let (recorded, reached) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(park::scope(gate, record), drive)
    })
    .await
    .context("the mutation waited")?;
    Ok((reached, recorded))
}

/// A claim budget spent inside a query also rolls back without an unclaimed edit.
#[tokio::test]
async fn a_claim_budget_spent_inside_a_try_keeps_a_locked_edit_unsettled() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let hook = claimed_edit(&fixture).await?;
    let before = fixture.variables(SESSION).await?;
    let mut client = fixture.pool.get().await?;
    let release = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()
        .await?;
    let released = release
        .execute(
            "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = $1",
            &[&TASK],
        )
        .await?;
    assert_eq!(released, 1);

    let (parked, recorded) = record_parked_at(
        Phase::Prepare,
        owner.record_file_mutation(fixture.scope(), &hook, true),
    )
    .await?;

    // The release is still open here.
    let stored = fixture.variables(SESSION).await?;
    release.commit().await?;
    assert!(parked, "the claim scope never parsed a claim query");
    let error = recorded.expect_err("the task row stayed locked through both attempts");
    assert!(
        error.is::<super::ClaimSpent>(),
        "unexpected error: {error:#}"
    );
    assert_eq!(stored, before);
    Ok(())
}

/// The claim budget runs out while the first query's read of the timeouts in force is answered.
#[tokio::test]
async fn a_claim_budget_spent_during_the_timeout_read_retries_the_claim() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let hook = claimed_edit(&fixture).await?;

    let (parked, recorded) = record_parked_at(
        Phase::Save,
        owner.record_file_mutation(fixture.scope(), &hook, true),
    )
    .await?;

    assert!(parked, "the claim scope never read the timeouts in force");
    recorded.context("the mutation failed when its claim budget ran out after the read")?;
    let stored = fixture.variables(SESSION).await?;
    assert!(stored["session_unclaimed_edits"].is_null());
    assert_eq!(
        stored["task_edited_files"][TASK.to_string()],
        json!(["ours.rs"])
    );
    Ok(())
}

/// The claim budget runs out while a claim query's bounds and parse are answered.
#[tokio::test]
async fn a_claim_budget_spent_during_the_parse_retries_the_claim() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let hook = claimed_edit(&fixture).await?;

    let (parked, recorded) = record_parked_at(
        Phase::Prepare,
        owner.record_file_mutation(fixture.scope(), &hook, true),
    )
    .await?;

    assert!(parked, "the claim scope never parsed a claim query");
    recorded.context("the mutation failed when its claim budget ran out after the parse")?;
    let stored = fixture.variables(SESSION).await?;
    assert!(stored["session_unclaimed_edits"].is_null());
    assert_eq!(
        stored["task_edited_files"][TASK.to_string()],
        json!(["ours.rs"])
    );
    Ok(())
}

/// Under a hook deadline shorter than the claim budget, a spent claim scope is the hook's own
/// deadline, so the mutation reports the unsettled claim and records nothing.
#[tokio::test]
async fn a_hook_deadline_inside_the_claim_budget_leaves_a_visible_refusal() -> Result<()> {
    let fixture = Fixture::new().await?;
    let hook = claimed_edit(&fixture).await?;
    let before = fixture.variables(SESSION).await?;
    let scope = HookEditScope {
        deadline: Instant::now() + Duration::from_millis(600),
        ..fixture.scope()
    };
    let values = Map::from_iter([("hooks.edit_claim_wait_ms".to_owned(), json!(750))]);
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None)
        .with_structured_limits(scope.deadline, super::structured_claim_wait(&values));

    let (parked, recorded) =
        record_parked_at(Phase::Save, owner.record_file_mutation(scope, &hook, true)).await?;

    assert!(parked, "the first attempt reached the claim query");
    let error = recorded.expect_err("the mutation outlived its hook deadline");
    assert!(
        error.is::<super::ClaimSpent>(),
        "unexpected error: {error:#}"
    );
    assert_eq!(fixture.variables(SESSION).await?, before);
    Ok(())
}

/// The direct path reads the claim under the hook deadline before its claim scope, so a locked
/// table ends the mutation on that deadline, and nothing is recorded.
#[tokio::test]
async fn a_locked_task_table_fails_the_mutation_on_its_hook_deadline() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let hook = claimed_edit(&fixture).await?;
    let before = fixture.variables(SESSION).await?;
    let scope = HookEditScope {
        deadline: Instant::now() + Duration::from_secs(1),
        ..fixture.scope()
    };
    let mut client = fixture.pool.get().await?;
    let blocker = client.transaction().await?;
    blocker
        .batch_execute("LOCK TABLE tasks IN ACCESS EXCLUSIVE MODE")
        .await?;

    let recorded = tokio::time::timeout(
        Duration::from_secs(10),
        owner.record_file_mutation(scope, &hook, true),
    )
    .await
    .context("the mutation waited for the table")?;

    // The table is still locked here.
    let stored = fixture.variables(SESSION).await?;
    blocker.rollback().await?;
    recorded.expect_err("the mutation recorded an edit without reading the claim");
    assert_eq!(stored, before);
    Ok(())
}

/// Holds the task lock until the first attempt rolls back and runs `change` before the retry.
async fn record_changed_before_the_rerun(
    fixture: &Fixture,
    hook: &HookEvent,
    change: impl Future<Output = Result<()>>,
) -> Result<Result<()>> {
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let mut holder = fixture.pool.get().await?;
    let locked = holder.build_transaction().start().await?;
    locked
        .query_one("SELECT id FROM tasks WHERE id = $1 FOR UPDATE", &[&TASK])
        .await?;
    let record = owner.record_file_mutation(fixture.scope(), hook, true);
    let (parked, recorded) = tokio::time::timeout(
        Duration::from_secs(10),
        super::pause::while_parked(super::pause::Point::Rerun, record, async {
            locked.commit().await?;
            change.await
        }),
    )
    .await
    .context("the mutation waited")??;
    ensure!(parked, "the mutation never reran");
    Ok(recorded)
}

/// The rerun admits the session again, so a session that no longer matches records nothing.
#[tokio::test]
async fn a_rerun_for_a_session_that_changed_records_nothing() -> Result<()> {
    let fixture = Fixture::new().await?;
    let hook = claimed_edit(&fixture).await?;
    let before = fixture.variables(SESSION).await?;
    let recorded = record_changed_before_the_rerun(&fixture, &hook, async {
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET source = 'claude' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        Ok(())
    })
    .await?;

    recorded.expect_err("the rerun admitted a session that no longer matches");
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(
        stored["session_unclaimed_edits"],
        before["session_unclaimed_edits"]
    );
    assert_eq!(stored["task_edited_files"], before["task_edited_files"]);
    Ok(())
}

#[tokio::test]
async fn a_claim_transferred_before_the_retry_is_never_credited() -> Result<()> {
    let fixture = Fixture::new().await?;
    let hook = claimed_edit(&fixture).await?;
    let task = TASK.to_string();
    record_changed_before_the_rerun(&fixture, &hook, async {
        let changed = fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $2 WHERE id = $1",
                &[&TASK, &SIBLING],
            )
            .await?;
        assert_eq!(changed, 1);
        let current = fixture
            .pool
            .read_snapshot(async |tx| super::claim_is_current(tx, SIBLING, PROJECT, &task).await)
            .await?;
        assert!(current, "the sibling now owns the claim");
        Ok(())
    })
    .await??;
    assert_path_unclaimed(&fixture.variables(SESSION).await?, fixture.root());
    assert!(fixture.variables(SIBLING).await?["task_edited_files"].is_null());
    Ok(())
}

/// The rerun records only content the first attempt read, so a path written since then gets
/// nothing and keeps the overlap marked with that write; an unchanged path of the same edit is
/// recorded, and its overlap cleared.
#[tokio::test]
async fn a_rerun_records_no_path_written_after_the_first_attempt() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root();
    let mut hook = claimed_edit(&fixture).await?;
    fs::write(fixture.worktree.join("kept.rs"), b"kept")?;
    hook.data.insert(
        "canonical_edit_file_paths".into(),
        json!(["ours.rs", "kept.rs"]),
    );
    let recorded = record_changed_before_the_rerun(&fixture, &hook, async {
        fs::write(fixture.worktree.join("ours.rs"), b"rewritten")?;
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE session_variables
                 SET variables = jsonb_set(variables, ARRAY[$3], jsonb_build_object($2::text,
                     '[\"ours.rs\", \"kept.rs\"]'::jsonb))
                 WHERE session_id = $1",
                &[&SESSION, &root, &OVERLAPS],
            )
            .await?;
        Ok(())
    })
    .await?;

    recorded.context("the rerun failed")?;
    let stored = fixture.variables(SESSION).await?;
    assert!(stored["session_unclaimed_edits"].is_null());
    assert_eq!(
        stored[OVERLAPS][root],
        json!(["ours.rs"]),
        "the rerun cleared an overlap newer than its edit, or kept one it recorded"
    );
    assert_eq!(
        stored["task_edited_files"][TASK.to_string()],
        json!(["kept.rs"]),
        "the changed path was recorded, or the unchanged one was not"
    );
    Ok(())
}

/// A rerun that records no path leaves the overlaps exactly as it found them, entries it
/// cannot read included, and records no edit.
#[tokio::test]
async fn a_rerun_that_records_nothing_leaves_the_overlaps_untouched() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root();
    let hook = claimed_edit(&fixture).await?;
    let before = fixture.variables(SESSION).await?;
    let recorded = record_changed_before_the_rerun(&fixture, &hook, async {
        fs::write(fixture.worktree.join("ours.rs"), b"rewritten")?;
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE session_variables
                 SET variables = jsonb_set(variables, ARRAY[$3], jsonb_build_object($2::text,
                     '[\"ours.rs\", 7]'::jsonb))
                 WHERE session_id = $1",
                &[&SESSION, &root, &OVERLAPS],
            )
            .await?;
        Ok(())
    })
    .await?;

    recorded.context("the rerun failed")?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(
        stored[OVERLAPS],
        json!({root: ["ours.rs", 7]}),
        "a rerun that recorded nothing changed the overlaps"
    );
    assert_eq!(
        stored["session_unclaimed_edits"],
        before["session_unclaimed_edits"]
    );
    assert!(
        stored["task_edited_files"].is_null(),
        "{}",
        stored["task_edited_files"]
    );
    Ok(())
}

/// A query sent under the spent budget would fail, so the answer also shows that none was.
#[tokio::test]
async fn a_spent_claim_budget_answers_unclaimed_without_a_query() -> Result<()> {
    let fixture = Fixture::new().await?;
    let task = TASK.to_string();
    let held = async |until: Instant| {
        fixture
            .pool
            .transaction(None, async |tx| {
                tx.bounded_scope(until.into(), async |claims| {
                    super::hold_claim_with_limit(
                        claims,
                        SESSION,
                        PROJECT,
                        &task,
                        until,
                        super::ClaimLimit::ClaimBudget,
                    )
                    .await
                })
                .await
            })
            .await
    };

    assert!(
        !held(Instant::now()).await?,
        "a spent budget held the claim"
    );
    assert!(held(Instant::now() + Duration::from_secs(5)).await?);
    Ok(())
}

/// A task move can lock the session-variables table and then wait for a task row, so a mutation
/// that waits for the table must not hold one.
#[tokio::test]
async fn a_mutation_waiting_for_the_variables_table_holds_no_task_row() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root();
    let task = TASK.to_string();
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    fs::write(fixture.worktree.join("ours.rs"), b"ours")?;
    fixture
        .seed(
            SESSION,
            &json!({
                "claimed_tasks": {(&task): true},
                "task_tool_bindings": {"codex:call": {
                    "started_at": 100, "task_id": task, "checkout_tasks": {(root): task}
                }},
            }),
        )
        .await?;
    let hook = event(
        HookEventType::AfterTool,
        &fixture.worktree,
        Some("call"),
        json!({
            "tool_name": "Edit", "canonical_structured_mutation": true,
            "canonical_edit_file_paths": ["ours.rs"],
        }),
    );
    let mut client = fixture.pool.get().await?;
    let table = client.transaction().await?;
    table
        .batch_execute("LOCK TABLE session_variables IN SHARE MODE")
        .await?;

    let record = owner.record_file_mutation(fixture.scope(), &hook, true);
    let observe = async {
        loop {
            let waiting: bool = table
                .query_one(
                    "SELECT EXISTS (
                         SELECT 1 FROM pg_locks
                         WHERE locktype = 'relation' AND NOT granted
                           AND relation = 'session_variables'::regclass
                           AND database = (SELECT oid FROM pg_database
                                           WHERE datname = current_database())
                           AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await?
                .get(0);
            if waiting {
                break;
            }
        }
        let free = table
            .query_opt(
                "SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE SKIP LOCKED",
                &[&TASK],
            )
            .await?
            .is_some();
        table.rollback().await?;
        anyhow::Ok(free)
    };
    let (recorded, free) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(record, observe)
    })
    .await
    .context("the mutation never waited for the table, or never ended")?;

    assert!(free?, "the waiting mutation held its task row");
    recorded?;
    let stored = fixture.variables(SESSION).await?;
    assert_eq!(stored["task_edited_files"][&task], json!(["ours.rs"]));
    assert!(stored["session_unclaimed_edits"].is_null(), "{stored}");
    Ok(())
}
