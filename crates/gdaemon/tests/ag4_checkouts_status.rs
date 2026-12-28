//! Replay the worktree status tools (abandon, reactivate, mark merged, set note) without
//! starting the checkout family.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_agents::mcp::{VerifiedCurrentSession, call_with_session};
use gobby_core::admission::Caller;
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: Uuid = uuid::uuid!("5d0f6a3e-2f7c-4c8e-9a51-0e2b7d6c4f11");
const MACHINE: Uuid = uuid::uuid!("0b6f2c1d-8e3a-4f57-b9d2-7c4e1a5f3b20");
const REMOTE_MACHINE: Uuid = uuid::uuid!("6e1a9c3f-2b4d-4e8a-a7f1-3d5c9b2e8a41");
const FOREIGN_MACHINE: Uuid = uuid::uuid!("9a3e5c7b-1d2f-4a6e-8c0b-4f7d2e9a1c53");
const OWNER: Uuid = uuid::uuid!("3c8b1e5a-7d2f-4b9c-a6e0-1f4d8c2b7e62");
const FOREIGN_USER: Uuid = uuid::uuid!("7f2d4b9e-3a1c-4e6f-b8d5-2c9a1e7f4b73");
const WORKTREE: Uuid = uuid::uuid!("2a7e4c1f-9b3d-4f8a-a2c6-5e1b9d3f7a84");
const CLONE: Uuid = uuid::uuid!("8d4b2f6a-1e9c-4a3d-b7f5-6c2e8a4d1b95");
const TASK: Uuid = uuid::uuid!("4e9c1a7d-5b2f-4d8e-9a3c-7f1e5b9d2c06");
const SESSION: Uuid = uuid::uuid!("1b5f8d3a-6c9e-4a2b-8f4d-9e3a7c1b5d17");
const NOTE_WRITER: Uuid = uuid::uuid!("6c3a9e1d-4f7b-4c2e-a5d8-1b9f3e7c4a28");
const NOTE_DEFINITION: Uuid = uuid::uuid!("9e1d5b3f-7a4c-4e9b-b2f6-3d8a1c5e9f39");
const REFERENCE_MAIN: Uuid = uuid::uuid!("d0d00000-0000-4000-8000-000000000001");
const REFERENCE_TWIN: Uuid = uuid::uuid!("d0d00000-0000-4000-8000-000000000002");
const REFERENCE_UNKNOWN: Uuid = uuid::uuid!("d0d00000-0000-4000-8000-0000000000ff");
const NOTE_WRITER_ROLE: &str = "synthetic-checkout-note-writer";

const REFERENCE: &str =
    include_str!("../../../tests/contracts/checkouts_remote/cases/reference.json");

fn git(directory: &Path, arguments: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(arguments)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn pool_for(database: &RunDatabase) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-ag4-status-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn context_for(pool: &Arc<Pool>, home: std::path::PathBuf) -> FamilyContext {
    let empty = FamilyContext::unconfigured();
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: empty.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home,
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    })
}

fn owner_caller() -> Caller {
    Caller::ApiKey {
        user_id: OWNER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: Uuid::nil().to_string(),
    }
}

/// Seed the owner, this machine, the project and the caller session every case shares.
fn seed_common(db: &mut postgres::Client) -> Result<()> {
    db.execute(
        "INSERT INTO users(id,email,name,password_hash) VALUES ($1,'status@example.invalid','Status fixture','fixture')",
        &[&OWNER],
    )?;
    db.execute(
        "INSERT INTO machines(id,hostname,owner_user_id) VALUES ($1,'status-fixture',$2)",
        &[&MACHINE, &OWNER],
    )?;
    db.execute(
        "INSERT INTO projects(id,name) VALUES ($1,'synthetic-launch-project')",
        &[&PROJECT],
    )?;
    db.execute(
        "INSERT INTO sessions(id,external_id,machine_id,source,project_id,status) VALUES ($1,'status-fixture',$2,'test',$3,'active')",
        &[&SESSION, &MACHINE, &PROJECT],
    )?;
    Ok(())
}

struct Fixture {
    _database: RunDatabase,
    temp: tempfile::TempDir,
    worktree_path: std::path::PathBuf,
    pool: Arc<Pool>,
    context: FamilyContext,
}

impl Fixture {
    /// Seed the recorded starting rows, a Git source with `existing-worktree` linked at the
    /// recorded path, and, when `note_writer` is set, a session whose definition grants
    /// note management.
    fn prepare(status: &str, note_writer: bool) -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated status hub")?;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("gobby");
        std::fs::create_dir(&home)?;
        std::fs::write(home.join("machine_id"), MACHINE.to_string())?;
        let worktree_path = home.join("worktrees/synthetic-launch-project/existing-worktree");
        let clone_path = home.join("clones/synthetic-launch-project/existing-clone");
        let remote = format!("file://{}/remote.git", root.display());

        let source = root.join("source");
        std::fs::create_dir(&source)?;
        git(&source, &["init", "--initial-branch=main"])?;
        git(&source, &["config", "user.name", "AG-4 fixture"])?;
        git(&source, &["config", "user.email", "ag4@example.invalid"])?;
        std::fs::write(source.join("tracked.txt"), "tracked\n")?;
        git(&source, &["add", "tracked.txt"])?;
        git(&source, &["commit", "-m", "fixture"])?;
        std::fs::create_dir_all(worktree_path.parent().context("worktree parent")?)?;
        git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                "existing-worktree",
                worktree_path.to_str().context("worktree path")?,
                "main",
            ],
        )?;

        let mut db = connect_readwrite_without_grant(database.url())?;
        seed_common(&mut db)?;
        db.execute(
            "INSERT INTO tasks(id,project_id,title,validation_criteria) VALUES ($1,$2,'Checkout status fixture','Check status rows')",
            &[&TASK, &PROJECT],
        )?;
        // This machine's checkout of the project stands in for Python's project Git manager.
        db.execute(
            "INSERT INTO project_checkouts(machine_id,project_id,root_path) VALUES ($1,$2,$3)",
            &[&MACHINE, &PROJECT, &source.to_str().context("source path")?],
        )?;
        db.execute(
            "INSERT INTO worktrees(id,project_id,machine_id,branch_name,worktree_path,status,last_activity_at) VALUES ($1,$2,$3,'existing-worktree',$4,$5,now())",
            &[&WORKTREE, &PROJECT, &MACHINE, &worktree_path.to_str().context("worktree path")?, &status],
        )?;
        db.execute(
            "INSERT INTO clones(id,project_id,machine_id,branch_name,clone_path,remote_url) VALUES ($1,$2,$3,'existing-clone',$4,$5)",
            &[&CLONE, &PROJECT, &MACHINE, &clone_path.to_str().context("clone path")?, &remote],
        )?;
        if note_writer {
            let definition = json!({
                "name": NOTE_WRITER_ROLE,
                "prompts": {"agent": "Fixture"},
                "workflows": {"rule_selectors": {"include": []}},
                "capabilities": ["manage_worktree_notes"],
            })
            .to_string();
            db.execute(
                "INSERT INTO agent_definitions(id,project_id,name,definition_json) VALUES ($1,$2,$3,$4::text::jsonb)",
                &[&NOTE_DEFINITION, &PROJECT, &NOTE_WRITER_ROLE, &definition],
            )?;
            db.execute(
                "INSERT INTO sessions(id,external_id,machine_id,source,project_id,status) VALUES ($1,'status-note-writer',$2,'test',$3,'active')",
                &[&NOTE_WRITER, &MACHINE, &PROJECT],
            )?;
            db.execute(
                "INSERT INTO session_variables(session_id,variables) VALUES ($1,$2::text::jsonb)",
                &[
                    &NOTE_WRITER,
                    &json!({"_agent_type": NOTE_WRITER_ROLE}).to_string(),
                ],
            )?;
        }
        drop(db);
        let pool = pool_for(&database)?;
        let context = context_for(&pool, home);
        Ok(Self {
            _database: database,
            temp,
            worktree_path,
            pool,
            context,
        })
    }

    fn materialize(&self, value: &Value) -> Result<Value> {
        let root = self.temp.path().canonicalize()?;
        let root = root.to_str().context("fixture root")?;
        let mut encoded = value.to_string().replace("<case>", root);
        for (placeholder, id) in [
            ("@project@", PROJECT),
            ("@local-machine@", MACHINE),
            ("@worktree@", WORKTREE),
            ("@clone@", CLONE),
            ("@task:checkout@", TASK),
            ("@parent@", SESSION),
            ("@note-writer@", NOTE_WRITER),
        ] {
            encoded = encoded.replace(placeholder, &id.to_string());
        }
        Ok(serde_json::from_str(&encoded)?)
    }

    async fn snapshots(&self) -> Result<Value> {
        let conn = self.pool.get().await?;
        Ok(conn
            .query_one(
                "SELECT jsonb_build_object(
                 'worktrees',(SELECT jsonb_agg(to_jsonb(w) ORDER BY id) FROM worktrees w),
                 'clones',(SELECT jsonb_agg(to_jsonb(c) ORDER BY id) FROM clones c),
                 'worktree_notes',COALESCE((SELECT jsonb_agg(to_jsonb(n) ORDER BY worktree_id) FROM worktree_notes n),'[]'::jsonb),
                 'tasks',(SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t WHERE id=$1),
                 'sessions',(SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s))",
                &[&TASK],
            )
            .await?
            .get(0))
    }

    async fn call(&self, session: Uuid, tool: &str, arguments: &Value) -> Value {
        call_with_session(
            &self.context,
            PROJECT,
            &owner_caller(),
            VerifiedCurrentSession::from_verified_dispatch(session),
            "gobby-worktrees",
            tool,
            arguments,
        )
        .await
        .unwrap_or_else(|err| gobby_core::domain_error::mcp::error_result(&err))
    }
}

/// Mask every timestamp the recorder wrote as `<datetime>`.
fn mask_times(value: &mut Value, fields: &[&str]) {
    for field in fields {
        if let Some(time) = value[*field].as_str()
            && chrono::DateTime::parse_from_rfc3339(time).is_ok()
        {
            value[*field] = json!("<datetime>");
        }
    }
}

fn status_snapshot(snapshot: &Value) -> Value {
    let mut rows = json!({
        "worktrees": snapshot["worktrees"],
        "clones": snapshot["clones"],
        "worktree_notes": snapshot["worktree_notes"],
    });
    for table in ["worktrees", "clones", "worktree_notes"] {
        for row in rows[table].as_array_mut().into_iter().flatten() {
            mask_times(
                row,
                &[
                    "created_at",
                    "updated_at",
                    "last_activity_at",
                    "merged_at",
                    "cleanup_after",
                ],
            );
        }
    }
    crate::ag4_checkouts_sync::python_recorded_checkout_rows(rows)
}

fn recorded_rows(snapshot: &Value) -> Value {
    json!({
        "worktrees": snapshot["worktrees"],
        "clones": snapshot["clones"],
        "worktree_notes": snapshot["worktree_notes"],
    })
}

fn tool_name(identity: &str) -> Result<&str> {
    identity
        .strip_prefix("MCP gobby-worktrees:")
        .context("worktree MCP identity")
}

async fn replay(shard: &str) -> Result<Vec<String>> {
    let shard: Value = serde_json::from_str(shard)?;
    let identity = shard["identity"].as_str().context("status identity")?;
    let tool = tool_name(identity)?;
    let cases = shard["cases"].as_array().context("status cases")?;
    assert!(!cases.is_empty(), "{identity}: empty status shard");
    let mut differences = Vec::new();

    for case in cases {
        let recorded_before = &case["db"]["before"];
        let status = recorded_before["worktrees"][0]["status"]
            .as_str()
            .context("recorded worktree status")?
            .to_owned();
        let note_writer = recorded_before["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|session| session["id"] == "@note-writer@");
        let fixture =
            tokio::task::spawn_blocking(move || Fixture::prepare(&status, note_writer)).await??;
        let before = fixture.snapshots().await?;
        assert_eq!(
            status_snapshot(&before),
            fixture.materialize(&recorded_rows(recorded_before))?,
            "{identity}: status fixture does not match the recorded starting rows"
        );

        let arguments = fixture.materialize(&case["arguments"])?;
        let caller = if note_writer { NOTE_WRITER } else { SESSION };
        let mut actual = fixture.call(caller, tool, &arguments).await;
        mask_times(&mut actual, &["updated_at"]);

        let after = fixture.snapshots().await?;
        assert_eq!(
            after["tasks"], before["tasks"],
            "{identity}: task rows changed"
        );
        assert_eq!(
            after["sessions"], before["sessions"],
            "{identity}: session rows changed"
        );
        let expected = json!({
            "envelope": fixture.materialize(&case["envelope"])?,
            "rows": fixture.materialize(&recorded_rows(&case["db"]["after"]))?,
        });
        let observed = json!({
            "envelope": {"result": actual},
            "rows": status_snapshot(&after),
        });
        if observed != expected {
            differences.push(format!(
                "{identity} {}: expected {expected}, got {observed}",
                case["variant"]
            ));
        }
    }
    Ok(differences)
}

const ABANDON: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-abandon-worktree.json"
);
const REACTIVATE: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-reactivate-worktree.json"
);
#[cfg(unix)]
const MARK_MERGED: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-mark-worktree-merged.json"
);
const SET_NOTE: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-set-worktree-note.json"
);

async fn assert_replay(shard: &str) -> Result<()> {
    let differences = replay(shard).await?;
    assert!(
        differences.is_empty(),
        "recorded worktree status differs: {differences:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn abandon_worktree() -> Result<()> {
    assert_replay(ABANDON).await
}

#[tokio::test]
async fn reactivate_worktree() -> Result<()> {
    assert_replay(REACTIVATE).await
}

#[cfg(unix)]
#[tokio::test]
async fn mark_worktree_merged() -> Result<()> {
    assert_replay(MARK_MERGED).await
}

#[tokio::test]
async fn set_worktree_note() -> Result<()> {
    assert_replay(SET_NOTE).await
}

/// Python refuses to mark a branch merged unless Git shows it is an ancestor of its base.
#[cfg(unix)]
#[tokio::test]
async fn mark_worktree_merged_refuses_an_unmerged_branch() -> Result<()> {
    let fixture = tokio::task::spawn_blocking(|| Fixture::prepare("active", false)).await??;
    let worktree_path = fixture.worktree_path.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::write(worktree_path.join("tracked.txt"), "diverged\n")?;
        git(&worktree_path, &["commit", "-am", "diverge"])?;
        Ok(())
    })
    .await??;
    let before = fixture.snapshots().await?;
    let actual = fixture
        .call(
            SESSION,
            "mark_worktree_merged",
            &json!({"worktree_id": WORKTREE.to_string()}),
        )
        .await;
    assert_eq!(
        actual,
        json!({
            "success": false,
            "error": "Cannot mark worktree as merged: branch 'existing-worktree' is not merged into 'main'",
        })
    );
    assert_eq!(
        fixture.snapshots().await?,
        before,
        "an unmerged branch changed rows"
    );
    Ok(())
}

async fn stored_merged_detail(fixture: &Fixture, id: Uuid) -> Result<Value> {
    let conn = fixture.pool.get().await?;
    let worktree: Value = conn
        .query_one(
            "WITH updated AS (
                UPDATE worktrees SET status='merged', base_branch='main',
                    merged_at=now(), cleanup_after=now() + interval '1 day'
                WHERE id=$1 RETURNING *
             ) SELECT to_jsonb(projection) FROM (
                SELECT id, project_id, machine_id, task_id, branch_name, worktree_path,
                       base_branch, agent_session_id, status, created_at, updated_at,
                       last_activity_at, merged_at, merge_state, cleanup_after, workspace_role
                FROM updated
             ) projection",
            &[&id],
        )
        .await?
        .get(0);
    assert!(worktree["merged_at"].is_string());
    assert!(worktree["cleanup_after"].is_string());
    Ok(json!({"worktree": worktree, "git_status": null}))
}

#[cfg(windows)]
#[tokio::test]
async fn unavailable_git_preserves_stored_checkout_detail() -> Result<()> {
    let fixture = tokio::task::spawn_blocking(|| Fixture::prepare("active", false)).await??;
    let worktree_path = fixture.worktree_path.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::write(worktree_path.join("tracked.txt"), "diverged\n")?;
        git(&worktree_path, &["commit", "-am", "diverge"])?;
        Ok(())
    })
    .await??;
    let expected = stored_merged_detail(&fixture, WORKTREE).await?;
    let actual = fixture
        .call(SESSION, "get_worktree", &json!({"worktree_id": WORKTREE}))
        .await;
    assert_eq!(actual, expected);
    Ok(())
}

#[tokio::test]
async fn remote_checkout_detail_preserves_stored_projection() -> Result<()> {
    let fixture = tokio::task::spawn_blocking(|| Fixture::prepare("active", false)).await??;
    let conn = fixture.pool.get().await?;
    conn.execute(
        "INSERT INTO machines(id,hostname,owner_user_id) VALUES ($1,'status-remote',$2)",
        &[&REMOTE_MACHINE, &OWNER],
    )
    .await?;
    conn.execute(
        "INSERT INTO worktrees(id,project_id,machine_id,branch_name,worktree_path,status)
         VALUES ($1,$2,$3,'remote-worktree','/node-only/remote-worktree','active')",
        &[&REFERENCE_MAIN, &PROJECT, &REMOTE_MACHINE],
    )
    .await?;
    drop(conn);
    let expected = stored_merged_detail(&fixture, REFERENCE_MAIN).await?;
    let actual = fixture
        .call(
            SESSION,
            "get_worktree",
            &json!({"worktree_id": REFERENCE_MAIN}),
        )
        .await;
    assert_eq!(actual, expected);
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn unavailable_git_does_not_mark_checkout_merged() -> Result<()> {
    let fixture = tokio::task::spawn_blocking(|| Fixture::prepare("active", false)).await??;
    let before = fixture.snapshots().await?;
    let actual = fixture
        .call(
            SESSION,
            "mark_worktree_merged",
            &json!({"worktree_id": WORKTREE}),
        )
        .await;
    assert_eq!(
        actual,
        json!({"success": false, "error": "Git manager not available"})
    );
    assert_eq!(fixture.snapshots().await?, before);
    Ok(())
}

/// Rows for the remote-node reference corpus: worktrees on another machine the owner holds.
struct ReferenceFixture {
    _database: RunDatabase,
    _temp: tempfile::TempDir,
    pool: Arc<Pool>,
    context: FamilyContext,
}

impl ReferenceFixture {
    fn prepare(twin: bool) -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated reference hub")?;
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?.join("gobby");
        std::fs::create_dir(&home)?;
        std::fs::write(home.join("machine_id"), MACHINE.to_string())?;
        let mut db = connect_readwrite_without_grant(database.url())?;
        seed_common(&mut db)?;
        db.execute(
            "INSERT INTO users(id,email,name,password_hash) VALUES ($1,'foreign@example.invalid','Foreign fixture','fixture')",
            &[&FOREIGN_USER],
        )?;
        db.execute(
            "INSERT INTO machines(id,hostname,owner_user_id) VALUES ($1,'status-remote',$2),($3,'status-foreign',$4)",
            &[&REMOTE_MACHINE, &OWNER, &FOREIGN_MACHINE, &FOREIGN_USER],
        )?;
        let mut seeded = vec![(REFERENCE_MAIN, "main")];
        if twin {
            seeded.push((REFERENCE_TWIN, "twin"));
        }
        for (id, name) in seeded {
            db.execute(
                "INSERT INTO worktrees(id,project_id,machine_id,branch_name,worktree_path,base_branch,status) VALUES ($1,$2,$3,$4,$5,'main','active')",
                &[
                    &id,
                    &PROJECT,
                    &REMOTE_MACHINE,
                    &format!("synthetic/{name}"),
                    &format!("/node-only/{REMOTE_MACHINE}/worktrees/{name}"),
                ],
            )?;
        }
        drop(db);
        let pool = pool_for(&database)?;
        let context = context_for(&pool, home);
        Ok(Self {
            _database: database,
            _temp: temp,
            pool,
            context,
        })
    }

    async fn rows(&self) -> Result<Value> {
        let conn = self.pool.get().await?;
        Ok(conn
            .query_one(
                "SELECT jsonb_build_object(
                 'worktrees',COALESCE((SELECT jsonb_agg(jsonb_build_object(
                     'id',id,'machine_id',machine_id,'project_id',project_id,
                     'branch_name',branch_name,'base_branch',base_branch,'status',status,
                     'cleanup_after',cleanup_after,'worktree_path',worktree_path,
                     'merged_at',merged_at) ORDER BY id) FROM worktrees),'[]'::jsonb),
                 'clones',COALESCE((SELECT jsonb_agg(to_jsonb(c)) FROM clones c),'[]'::jsonb),
                 'worktree_notes',COALESCE((SELECT jsonb_agg(to_jsonb(n)) FROM worktree_notes n),'[]'::jsonb))",
                &[],
            )
            .await?
            .get(0))
    }
}

fn materialize_reference(value: &Value) -> Result<Value> {
    let mut encoded = value.to_string();
    for (placeholder, id) in [
        ("@worktree:main@", REFERENCE_MAIN),
        ("@worktree:twin@", REFERENCE_TWIN),
        ("@uuid:1@", REFERENCE_UNKNOWN),
        ("@remote-machine@", REMOTE_MACHINE),
        ("@local-machine@", MACHINE),
        ("@project@", PROJECT),
    ] {
        encoded = encoded.replace(placeholder, &id.to_string());
    }
    Ok(serde_json::from_str(&encoded)?)
}

/// Replay every reference case for one tool: owned remote row, foreign owner, unknown id and
/// an ambiguous prefix.
async fn replay_reference(tool: &str) -> Result<Vec<String>> {
    let corpus: Value = serde_json::from_str(REFERENCE)?;
    let cases: Vec<&Value> = corpus["cases"]
        .as_array()
        .context("reference cases")?
        .iter()
        .filter(|case| case["input"]["tool"] == tool)
        .collect();
    assert_eq!(cases.len(), 4, "{tool}: expected four reference cases");
    let mut differences = Vec::new();
    for case in cases {
        let id = case["id"].as_str().context("reference id")?;
        let twin = case["input"]["seed"]["worktrees"].get("twin").is_some();
        let fixture =
            tokio::task::spawn_blocking(move || ReferenceFixture::prepare(twin)).await??;
        let caller = match case["input"]["caller"].as_str() {
            Some("foreign") => Caller::ApiKey {
                user_id: FOREIGN_USER.to_string(),
                machine_id: FOREIGN_MACHINE.to_string(),
                key_id: Uuid::nil().to_string(),
            },
            None => owner_caller(),
            Some(other) => anyhow::bail!("{id}: unknown reference caller {other}"),
        };
        let arguments = materialize_reference(&case["input"]["args"])?;
        let actual = call_with_session(
            &fixture.context,
            PROJECT,
            &caller,
            VerifiedCurrentSession::from_verified_dispatch(SESSION),
            "gobby-worktrees",
            tool,
            &arguments,
        )
        .await
        .unwrap_or_else(|err| gobby_core::domain_error::mcp::error_result(&err));
        let rows = fixture.rows().await?;
        let expected = json!({
            "result": materialize_reference(&case["expect"]["result"])?,
            "worktrees": materialize_reference(&case["expect"]["rows"]["worktrees"])?,
            "clones": [],
            "worktree_notes": [],
        });
        let observed = json!({
            "result": actual,
            "worktrees": rows["worktrees"],
            "clones": rows["clones"],
            "worktree_notes": rows["worktree_notes"],
        });
        if observed != expected {
            differences.push(format!("{id}: expected {expected}, got {observed}"));
        }
    }
    Ok(differences)
}

async fn assert_reference(tool: &str) -> Result<()> {
    let differences = replay_reference(tool).await?;
    assert!(
        differences.is_empty(),
        "reference worktree status differs: {differences:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn abandon_worktree_reference() -> Result<()> {
    assert_reference("abandon_worktree").await
}

#[tokio::test]
async fn reactivate_worktree_reference() -> Result<()> {
    assert_reference("reactivate_worktree").await
}

#[tokio::test]
async fn mark_worktree_merged_reference() -> Result<()> {
    assert_reference("mark_worktree_merged").await
}

#[tokio::test]
async fn set_worktree_note_reference() -> Result<()> {
    assert_reference("set_worktree_note").await
}
