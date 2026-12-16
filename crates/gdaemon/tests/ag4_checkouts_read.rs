use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
use gobby_agents::CheckoutsFamily;
use gobby_agents::effects::MachineEffects;
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const PROJECT: &str = "b4481904-7270-4b2d-af72-4b5ce8bf119a";
const MACHINE: &str = "87a74ce1-9d33-469a-b5dc-22b0a940e11f";
const OWNER: &str = "326fbe4c-eacf-4b4d-b3d0-cac0bdf60ab2";
const WORKTREE: &str = "14cde9ed-4cea-47d0-a25e-88885193de13";
const CLONE: &str = "996f5aec-3241-4fb5-9093-4bae1e91885d";
const TASK: &str = "cb5f02a3-ff0a-475c-b502-35b96f945a5e";
const TIME: &str = "2020-01-02T03:04:05+00:00";

struct Fixture {
    family: CheckoutsFamily,
    context: FamilyContext,
    pool: Arc<Pool>,
    home: PathBuf,
    _temp: TempDir,
    _database: RunDatabase,
}

fn git(directory: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

impl Fixture {
    fn prepare(link_task: bool) -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated checkout read hub")?;
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        let project_home = "synthetic-launch-project";
        let source = home.join("source");
        let worktree = home
            .join("worktrees")
            .join(project_home)
            .join("existing-worktree");
        let clone = home
            .join("clones")
            .join(project_home)
            .join("existing-clone");
        std::fs::write(home.join("machine_id"), MACHINE)?;
        std::fs::create_dir(&source)?;
        std::fs::create_dir_all(worktree.parent().context("worktree parent")?)?;
        std::fs::create_dir_all(&clone)?;
        git(&source, &["init", "--initial-branch=main"])?;
        git(
            &source,
            &[
                "-c",
                "user.name=Checkout fixture",
                "-c",
                "user.email=checkout@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        )?;
        git(&source, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        let worktree_path = worktree.to_str().context("worktree path")?;
        git(
            &source,
            &["worktree", "add", "-b", "existing-worktree", worktree_path],
        )?;
        let source_path = source.to_str().context("source path")?;
        let clone_path = clone.to_str().context("clone path")?;
        let remote = format!("file://{}/remote.git", home.display());
        let project: Uuid = PROJECT.parse()?;
        let machine: Uuid = MACHINE.parse()?;
        let owner: Uuid = OWNER.parse()?;
        let worktree: Uuid = WORKTREE.parse()?;
        let clone: Uuid = CLONE.parse()?;
        let task: Uuid = TASK.parse()?;
        let mut db = connect_readwrite_without_grant(database.url())?;
        db.execute("INSERT INTO users(id, email, name, password_hash) VALUES ($1, 'checkout@example.invalid', 'Checkout fixture', 'fixture')", &[&owner])?;
        db.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'checkout-fixture', $2)",
            &[&machine, &owner],
        )?;
        db.execute(
            "INSERT INTO projects(id, name) VALUES ($1, $2)",
            &[&project, &project_home],
        )?;
        db.execute(
            "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&machine, &project, &source_path],
        )?;
        if link_task {
            db.execute("INSERT INTO tasks(id, project_id, title, validation_criteria) VALUES ($1, $2, 'Checkout read fixture', 'Read linked checkout')", &[&task, &project])?;
        }
        let task = link_task.then_some(task);
        db.execute(
            "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path, task_id, created_at, updated_at, last_activity_at) VALUES ($1, $2, $3, 'existing-worktree', $4, $5, $6::text::timestamptz, $6::text::timestamptz, $6::text::timestamptz)",
            &[&worktree, &project, &machine, &worktree_path, &task, &TIME],
        )?;
        db.execute(
            "INSERT INTO clones(id, project_id, machine_id, branch_name, clone_path, remote_url, task_id, created_at, updated_at) VALUES ($1, $2, $3, 'existing-clone', $4, $5, $6, $7::text::timestamptz, $7::text::timestamptz)",
            &[&clone, &project, &machine, &clone_path, &remote, &task, &TIME],
        )?;
        drop(db);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ag4-read-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let mut extensions = Extensions::new();
        let effects: Arc<dyn MachineEffects> = Arc::new(
            gobby_daemon::agent_effects::AgentEffects::new(home.clone(), None, Arc::clone(&pool)),
        );
        extensions.insert(effects);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.clone(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Ok(Self {
            family: CheckoutsFamily::new(),
            context,
            pool,
            home,
            _temp: temp,
            _database: database,
        })
    }

    async fn open(link_task: bool) -> Result<Self> {
        let fixture = tokio::task::spawn_blocking(move || Self::prepare(link_task)).await??;
        <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context)
            .await
            .map_err(|err| anyhow::anyhow!("checkout family start: {err:?}"))?;
        Ok(fixture)
    }

    fn materialize(&self, value: &Value) -> Result<Value> {
        let mut text = value.to_string();
        for (marker, replacement) in [
            ("@project@", PROJECT),
            ("@local-machine@", MACHINE),
            ("@worktree@", WORKTREE),
            ("@clone@", CLONE),
            ("@task:checkout@", TASK),
            ("<datetime>", TIME),
        ] {
            text = text.replace(marker, replacement);
        }
        let home = self.home.to_str().context("fixture home")?;
        Ok(serde_json::from_str(
            &text.replace("<case>/gobby", home).replace("<case>", home),
        )?)
    }

    fn caller(&self) -> Caller {
        Caller::ApiKey {
            user_id: OWNER.into(),
            machine_id: MACHINE.into(),
            key_id: Uuid::nil().to_string(),
        }
    }

    async fn rows(&self) -> Result<Value> {
        let conn = self.pool.get().await?;
        let row = conn.query_one(
            "SELECT jsonb_build_array((SELECT to_jsonb(w) FROM worktrees w WHERE id=$1), (SELECT to_jsonb(c) FROM clones c WHERE id=$2))",
            &[&WORKTREE.parse::<Uuid>()?, &CLONE.parse::<Uuid>()?],
        ).await?;
        Ok(row.try_get(0)?)
    }

    async fn http(&self, path: &str, arguments: &Value) -> Result<Value> {
        let mut uri = path.to_owned();
        if let Some(params) = arguments["params"].as_object() {
            let query = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(
                    params
                        .iter()
                        .filter_map(|(key, value)| value.as_str().map(|value| (key, value))),
                )
                .finish();
            uri.push('?');
            uri.push_str(&query);
        }
        let mut request = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .body(Body::empty())?;
        request
            .extensions_mut()
            .insert(Admission::Admitted(self.caller()));
        let response = <CheckoutsFamily as RouteFamily<()>>::serve_claim(
            &self.family,
            &(),
            ([127, 0, 0, 1], 4100).into(),
            request,
        )
        .await
        .expect_err("checkout family should answer the dormant request");
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body)?
        };
        Ok(json!({ "status": status, "body": body }))
    }

    async fn mcp(&self, server: &str, tool: &str, arguments: &Value) -> Result<Value> {
        let result = gobby_agents::mcp::call(
            &self.context,
            PROJECT.parse()?,
            &self.caller(),
            server,
            tool,
            arguments,
        )
        .await
        .unwrap_or_else(|err| gobby_core::domain_error::mcp::error_result(&err));
        Ok(json!({ "result": result }))
    }
}

async fn replay(shard: &str) -> Result<()> {
    let shard: Value = serde_json::from_str(shard)?;
    let identity = shard["identity"].as_str().context("checkout identity")?;
    let cases = shard["cases"].as_array().context("checkout cases")?;
    let fixture = Fixture::open(identity.ends_with("_by_task")).await?;
    let before = fixture.rows().await?;
    let mut failures = Vec::new();
    let mut count = 0;
    for case in cases {
        if case.get("caller").is_some() && case["caller"] != "api_key" {
            continue;
        }
        let arguments = fixture.materialize(&case["arguments"])?;
        let expected = fixture.materialize(&case["envelope"])?;
        let actual = if let Some(path) = identity.strip_prefix("HTTP GET ") {
            fixture.http(path, &arguments).await?
        } else {
            let (server, tool) = identity
                .strip_prefix("MCP ")
                .and_then(|entry| entry.split_once(':'))
                .context("MCP checkout identity")?;
            fixture.mcp(server, tool, &arguments).await?
        };
        count += 1;
        if actual != expected {
            failures.push(format!(
                "{}: expected {expected}, got {actual}",
                case["variant"]
            ));
        }
    }
    assert!(count > 0, "{identity}: fixture must contain replayed cases");
    assert_eq!(
        fixture.rows().await?,
        before,
        "{identity}: read paths must preserve checkout rows"
    );
    assert!(
        failures.is_empty(),
        "{identity}: recorded checkout read differs: {}",
        failures.join("\n")
    );
    Ok(())
}

macro_rules! recorded_read {
    ($test:ident, $shard:literal) => {
        #[tokio::test]
        async fn $test() -> Result<()> {
            let recorded = include_str!(concat!(
                "../../../tests/fixtures/port/ag4-checkouts/cases/",
                $shard,
                ".json"
            ));
            replay(recorded).await
        }
    };
}

recorded_read!(http_worktree_list, "http-get-api-source-control-worktrees");
recorded_read!(
    http_worktree_stats,
    "http-get-api-source-control-worktrees-stats"
);
recorded_read!(http_clone_list, "http-get-api-source-control-clones");
recorded_read!(mcp_worktree_get, "mcp-gobby-worktrees-get-worktree");
recorded_read!(mcp_worktree_list, "mcp-gobby-worktrees-list-worktrees");
recorded_read!(
    mcp_worktree_by_task,
    "mcp-gobby-worktrees-get-worktree-by-task"
);
recorded_read!(mcp_worktree_stats, "mcp-gobby-worktrees-get-worktree-stats");
recorded_read!(
    mcp_worktree_detect_stale,
    "mcp-gobby-worktrees-detect-stale-worktrees"
);
recorded_read!(mcp_clone_get, "mcp-gobby-clones-get-clone");
recorded_read!(mcp_clone_list, "mcp-gobby-clones-list-clones");
recorded_read!(mcp_clone_by_task, "mcp-gobby-clones-get-clone-by-task");
recorded_read!(mcp_clone_stats, "mcp-gobby-clones-get-clone-stats");
recorded_read!(
    mcp_clone_detect_stale,
    "mcp-gobby-clones-detect-stale-clones"
);
