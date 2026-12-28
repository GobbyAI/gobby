//! Replay checkout attribution without starting the checkout family or touching Git.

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

const PROJECT: Uuid = uuid::uuid!("b4481904-7270-4b2d-af72-4b5ce8bf119a");
const MACHINE: Uuid = uuid::uuid!("87a74ce1-9d33-469a-b5dc-22b0a940e11f");
const OWNER: Uuid = uuid::uuid!("326fbe4c-eacf-4b4d-b3d0-cac0bdf60ab2");
const WORKTREE: Uuid = uuid::uuid!("14cde9ed-4cea-47d0-a25e-88885193de13");
const CLONE: Uuid = uuid::uuid!("996f5aec-3241-4fb5-9093-4bae1e91885d");
const TASK: Uuid = uuid::uuid!("cb5f02a3-ff0a-475c-b502-35b96f945a5e");
const SESSION: Uuid = uuid::uuid!("aafdb44d-3b57-4685-94e5-9b2f91529e90");

struct Fixture {
    _database: RunDatabase,
    temp: tempfile::TempDir,
    pool: Arc<Pool>,
    context: FamilyContext,
}

impl Fixture {
    fn prepare(claimed_worktree: bool, claimed_clone: bool) -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated checkout hub")?;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("gobby");
        std::fs::create_dir(&home)?;
        std::fs::write(home.join("machine_id"), MACHINE.to_string())?;
        let worktree_path = home.join("worktrees/synthetic-launch-project/existing-worktree");
        let clone_path = home.join("clones/synthetic-launch-project/existing-clone");
        let remote = format!("file://{}/remote.git", root.display());
        let mut db = connect_readwrite_without_grant(database.url())?;
        db.execute(
            "INSERT INTO users(id,email,name,password_hash) VALUES ($1,'checkout@example.invalid','Checkout fixture','fixture')",
            &[&OWNER],
        )?;
        db.execute(
            "INSERT INTO machines(id,hostname,owner_user_id) VALUES ($1,'checkout-fixture',$2)",
            &[&MACHINE, &OWNER],
        )?;
        db.execute(
            "INSERT INTO projects(id,name) VALUES ($1,'synthetic-launch-project')",
            &[&PROJECT],
        )?;
        db.execute(
            "INSERT INTO sessions(id,external_id,machine_id,source,project_id,status) VALUES ($1,'checkout-fixture',$2,'test',$3,'active')",
            &[&SESSION, &MACHINE, &PROJECT],
        )?;
        db.execute(
            "INSERT INTO tasks(id,project_id,title,validation_criteria) VALUES ($1,$2,'Checkout attribution fixture','Check attribution rows')",
            &[&TASK, &PROJECT],
        )?;
        db.execute(
            "INSERT INTO worktrees(id,project_id,machine_id,branch_name,worktree_path,agent_session_id,last_activity_at) VALUES ($1,$2,$3,'existing-worktree',$4,$5,now())",
            &[&WORKTREE, &PROJECT, &MACHINE, &worktree_path.to_str().context("worktree path")?, &claimed_worktree.then_some(SESSION)],
        )?;
        db.execute(
            "INSERT INTO clones(id,project_id,machine_id,branch_name,clone_path,remote_url,agent_session_id) VALUES ($1,$2,$3,'existing-clone',$4,$5,$6)",
            &[&CLONE, &PROJECT, &MACHINE, &clone_path.to_str().context("clone path")?, &remote, &claimed_clone.then_some(SESSION)],
        )?;
        drop(db);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ag4-attribution-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let empty = FamilyContext::unconfigured();
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: empty.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home,
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Default::default(),
        });
        Ok(Self {
            _database: database,
            temp,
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
        ] {
            encoded = encoded.replace(placeholder, &id.to_string());
        }
        Ok(serde_json::from_str(&encoded)?)
    }

    async fn snapshots(&self) -> Result<Value> {
        let conn = self.pool.get().await?;
        Ok(conn.query_one(
            "SELECT jsonb_build_object('worktrees',(SELECT jsonb_agg(to_jsonb(w) ORDER BY id) FROM worktrees w),
             'clones',(SELECT jsonb_agg(to_jsonb(c) ORDER BY id) FROM clones c),
             'tasks',(SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t WHERE id=$1),
             'sessions',(SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s WHERE id=$2))",
            &[&TASK, &SESSION],
        ).await?.get(0))
    }
}

fn checkout_snapshot(snapshot: &Value) -> Value {
    let mut checkouts = json!({"worktrees":snapshot["worktrees"],"clones":snapshot["clones"]});
    for table in ["worktrees", "clones"] {
        for row in checkouts[table].as_array_mut().into_iter().flatten() {
            for field in ["created_at", "updated_at", "last_activity_at"] {
                if let Some(time) = row[field].as_str()
                    && chrono::DateTime::parse_from_rfc3339(time).is_ok()
                {
                    row[field] = json!("<datetime>");
                }
            }
        }
    }
    crate::ag4_checkouts_sync::python_recorded_checkout_rows(checkouts)
}

fn recorded_checkouts(snapshot: &Value) -> Value {
    json!({"worktrees":snapshot["worktrees"],"clones":snapshot["clones"]})
}

async fn replay(shard: &str) -> Result<Vec<String>> {
    let shard: Value = serde_json::from_str(shard)?;
    let identity = shard["identity"].as_str().context("checkout identity")?;
    let (server, tool) = identity
        .strip_prefix("MCP ")
        .and_then(|entry| entry.split_once(':'))
        .context("MCP checkout identity")?;
    let cases = shard["cases"].as_array().context("checkout cases")?;
    assert!(!cases.is_empty(), "{identity}: empty checkout shard");
    let mut differences = Vec::new();

    for case in cases {
        let recorded_before = &case["db"]["before"];
        let claimed_worktree = recorded_before["worktrees"][0]["agent_session_id"] == "@parent@";
        let claimed_clone = recorded_before["clones"][0]["agent_session_id"] == "@parent@";
        let fixture =
            tokio::task::spawn_blocking(move || Fixture::prepare(claimed_worktree, claimed_clone))
                .await??;
        let before = fixture.snapshots().await?;
        assert_eq!(
            checkout_snapshot(&before),
            fixture.materialize(&recorded_checkouts(recorded_before))?,
            "{identity}: checkout fixture does not match the recorded starting rows"
        );

        let arguments = fixture.materialize(&case["arguments"])?;
        let caller = Caller::ApiKey {
            user_id: OWNER.to_string(),
            machine_id: MACHINE.to_string(),
            key_id: Uuid::nil().to_string(),
        };
        let actual = call_with_session(
            &fixture.context,
            PROJECT,
            &caller,
            VerifiedCurrentSession::from_verified_dispatch(SESSION),
            server,
            tool,
            &arguments,
        )
        .await
        .unwrap_or_else(|err| gobby_core::domain_error::mcp::error_result(&err));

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
            "checkouts": fixture.materialize(&recorded_checkouts(&case["db"]["after"]))?,
        });
        let observed = json!({
            "envelope": {"result": actual},
            "checkouts": checkout_snapshot(&after),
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

#[tokio::test]
async fn claim_worktree() -> Result<()> {
    let differences = replay(include_str!(
        "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-claim-worktree.json"
    ))
    .await?;
    assert!(
        differences.is_empty(),
        "recorded checkout attribution differs: {differences:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn release_worktree() -> Result<()> {
    let differences = replay(include_str!(
        "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-release-worktree.json"
    ))
    .await?;
    assert!(
        differences.is_empty(),
        "recorded checkout attribution differs: {differences:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn link_task_to_worktree() -> Result<()> {
    let differences = replay(include_str!("../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-link-task-to-worktree.json")).await?;
    assert!(
        differences.is_empty(),
        "recorded checkout attribution differs: {differences:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn claim_clone() -> Result<()> {
    let differences = replay(include_str!(
        "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-clones-claim-clone.json"
    ))
    .await?;
    assert!(
        differences.is_empty(),
        "recorded checkout attribution differs: {differences:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn release_clone() -> Result<()> {
    let differences = replay(include_str!(
        "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-clones-release-clone.json"
    ))
    .await?;
    assert!(
        differences.is_empty(),
        "recorded checkout attribution differs: {differences:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn link_task_to_clone() -> Result<()> {
    let differences = replay(include_str!(
        "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-clones-link-task-to-clone.json"
    ))
    .await?;
    assert!(
        differences.is_empty(),
        "recorded checkout attribution differs: {differences:#?}"
    );
    Ok(())
}
