use std::path::PathBuf;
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

const HTTP: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/http-post-api-source-control-worktrees-cleanup.json"
);
const WORKTREES: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-cleanup-stale-worktrees.json"
);
const CLONES: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-clones-cleanup-stale-clones.json"
);
const TIME: &str = "2020-01-02T03:04:05+00:00";
const DIRS: [&str; 3] = [
    "source",
    "worktrees/synthetic-launch-project/existing-worktree",
    "clones/synthetic-launch-project/existing-clone",
];

struct Fixture {
    family: CheckoutsFamily,
    context: FamilyContext,
    pool: Arc<Pool>,
    home: PathBuf,
    owner: Uuid,
    machine: Uuid,
    project: Uuid,
    worktree: Uuid,
    clone: Uuid,
    _temp: TempDir,
    _database: RunDatabase,
}

impl Fixture {
    fn prepare() -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated cleanup hub")?;
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        for dir in DIRS {
            let path = home.join(dir);
            std::fs::create_dir_all(&path)?;
            std::fs::write(path.join("tracked.txt"), "cleanup fixture")?;
        }
        let [owner, machine, project, worktree, clone] = std::array::from_fn(|_| Uuid::new_v4());
        std::fs::write(home.join("machine_id"), machine.to_string())?;
        let [source_path, worktree_path, clone_path] =
            DIRS.map(|dir| home.join(dir).display().to_string());
        let remote = format!("file://{}/remote.git", home.display());
        let mut db = connect_readwrite_without_grant(database.url())?;
        db.execute("INSERT INTO users(id, email, name, password_hash) VALUES ($1, 'cleanup@example.invalid', 'Cleanup fixture', 'fixture')", &[&owner])?;
        db.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'cleanup-fixture', $2)",
            &[&machine, &owner],
        )?;
        db.execute(
            "INSERT INTO projects(id, name) VALUES ($1, 'synthetic-launch-project')",
            &[&project],
        )?;
        db.execute(
            "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&machine, &project, &source_path],
        )?;
        db.execute(
            "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path, base_branch, created_at, updated_at, last_activity_at) VALUES ($1, $2, $3, 'existing-worktree', $4, 'main', $5::text::timestamptz, $5::text::timestamptz, $5::text::timestamptz)",
            &[&worktree, &project, &machine, &worktree_path, &TIME],
        )?;
        db.execute(
            "INSERT INTO clones(id, project_id, machine_id, branch_name, clone_path, remote_url, base_branch, created_at, updated_at) VALUES ($1, $2, $3, 'existing-clone', $4, $5, 'main', $6::text::timestamptz, $6::text::timestamptz)",
            &[&clone, &project, &machine, &clone_path, &remote, &TIME],
        )?;
        drop(db);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ag4-cleanup-fixture".into(),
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
            owner,
            machine,
            project,
            worktree,
            clone,
            _temp: temp,
            _database: database,
        })
    }

    async fn open() -> Result<Self> {
        let fixture = tokio::task::spawn_blocking(Self::prepare).await??;
        <CheckoutsFamily as RouteFamily<()>>::start(&fixture.family, &fixture.context)
            .await
            .map_err(|error| anyhow::anyhow!("checkout family start: {error:?}"))?;
        Ok(fixture)
    }

    fn caller(&self, class: &str) -> Result<Caller> {
        match class {
            "api_key" => Ok(Caller::ApiKey {
                user_id: self.owner.to_string(),
                machine_id: self.machine.to_string(),
                key_id: Uuid::nil().to_string(),
            }),
            "break_glass" => Ok(Caller::BreakGlass),
            "ordinary_cookie" => Ok(Caller::Browser {
                user_id: self.owner.to_string(),
            }),
            _ => anyhow::bail!("unexpected admitted caller {class}"),
        }
    }

    fn materialize(&self, value: &Value) -> Result<Value> {
        let mut text = value.to_string();
        for (marker, id) in [
            ("@project@", self.project),
            ("@local-machine@", self.machine),
            ("@worktree@", self.worktree),
            ("@clone@", self.clone),
        ] {
            text = text.replace(marker, &id.to_string());
        }
        let home = self.home.to_str().context("fixture home")?;
        Ok(serde_json::from_str(&text.replace("<case>/gobby", home))?)
    }

    async fn rows(&self) -> Result<Value> {
        let conn = self.pool.get().await?;
        let row = conn.query_one(
            "SELECT jsonb_build_array((SELECT to_jsonb(w) FROM worktrees w WHERE id=$1), (SELECT to_jsonb(c) FROM clones c WHERE id=$2))",
            &[&self.worktree, &self.clone],
        ).await?;
        Ok(row.try_get(0)?)
    }

    fn assert_files_preserved(&self) -> Result<()> {
        for dir in DIRS {
            assert_eq!(
                std::fs::read_to_string(self.home.join(dir).join("tracked.txt"))?,
                "cleanup fixture",
                "{dir}: cleanup must preserve files",
            );
        }
        Ok(())
    }

    async fn http(&self, path: &str, case: &Value) -> Result<Value> {
        let arguments = self.materialize(&case["arguments"])?;
        let params = arguments["params"].as_object().context("HTTP query")?;
        let mut query = form_urlencoded::Serializer::new(String::new());
        for (name, value) in params {
            let scalar = value.to_string();
            query.append_pair(name, value.as_str().unwrap_or(&scalar));
        }
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(format!("{path}?{}", query.finish()))
            .body(Body::empty())?;
        let class = case["caller"].as_str().context("HTTP caller class")?;
        request
            .extensions_mut()
            .insert(Admission::Admitted(self.caller(class)?));
        let response = <CheckoutsFamily as RouteFamily<()>>::serve_claim(
            &self.family,
            &(),
            ([127, 0, 0, 1], 4100).into(),
            request,
        )
        .await
        .expect_err("checkout family should answer the dormant request");
        let status = response.status().as_u16();
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await?)?;
        Ok(json!({ "status": status, "body": body }))
    }
}

async fn mcp_preview(shard: &str) -> Result<(Value, Value)> {
    let fixture = Fixture::open().await?;
    let shard: Value = serde_json::from_str(shard)?;
    let (server, tool) = shard["identity"]
        .as_str()
        .and_then(|identity| identity.strip_prefix("MCP "))
        .and_then(|identity| identity.split_once(':'))
        .context("MCP cleanup identity")?;
    let case = &shard["cases"][0];
    let before = fixture.rows().await?;
    let mut result = gobby_agents::mcp::call(
        &fixture.context,
        fixture.project,
        &fixture.caller("api_key")?,
        server,
        tool,
        &case["arguments"],
    )
    .await
    .unwrap_or_else(|error| gobby_core::domain_error::mcp::error_result(&error));
    if result.get("success") == Some(&Value::Bool(true)) {
        result
            .as_object_mut()
            .context("MCP cleanup result")?
            .remove("success");
    }
    assert_eq!(
        fixture.rows().await?,
        before,
        "{tool}: preview changed storage"
    );
    fixture.assert_files_preserved()?;
    Ok((
        json!({ "result": result }),
        fixture.materialize(&case["envelope"])?,
    ))
}

#[tokio::test]
async fn recorded_mcp_worktree_cleanup_preview() -> Result<()> {
    let (actual, expected) = mcp_preview(WORKTREES).await?;
    assert_eq!(actual, expected, "recorded MCP worktree cleanup differs");
    Ok(())
}

#[tokio::test]
async fn recorded_mcp_clone_cleanup_preview() -> Result<()> {
    let (actual, expected) = mcp_preview(CLONES).await?;
    assert_eq!(actual, expected, "recorded MCP clone cleanup differs");
    Ok(())
}

fn http_path(shard: &Value) -> Result<&str> {
    shard["identity"]
        .as_str()
        .and_then(|value| value.strip_prefix("HTTP POST "))
        .context("HTTP cleanup identity")
}

fn normalize_http_times(mut value: Value) -> Value {
    if let Some(candidates) = value
        .pointer_mut("/body/candidates")
        .and_then(Value::as_array_mut)
    {
        for candidate in candidates {
            for field in ["created_at", "updated_at", "last_activity_at"] {
                if candidate[field]
                    .as_str()
                    .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
                {
                    candidate[field] = Value::String("<datetime>".into());
                }
            }
        }
    }
    value
}

#[tokio::test]
async fn recorded_http_cleanup_previews_for_admitted_callers() -> Result<()> {
    let fixture = Fixture::open().await?;
    let shard: Value = serde_json::from_str(HTTP)?;
    let path = http_path(&shard)?;
    let before = fixture.rows().await?;
    let mut comparisons = Vec::new();
    for case in shard["cases"].as_array().context("HTTP cleanup cases")? {
        // The front-door admission suite covers the three refused caller rows.
        if case["variant"] == "default" && case["envelope"]["status"] == 200 {
            comparisons.push((
                case["caller"].clone(),
                normalize_http_times(fixture.http(path, case).await?),
                fixture.materialize(&case["envelope"])?,
            ));
        }
    }
    assert_eq!(comparisons.len(), 3, "expected three admitted previews");
    assert_eq!(
        fixture.rows().await?,
        before,
        "HTTP previews changed storage"
    );
    fixture.assert_files_preserved()?;
    let failures: Vec<_> = comparisons
        .into_iter()
        .filter(|(_, actual, expected)| actual != expected)
        .collect();
    assert!(
        failures.is_empty(),
        "recorded HTTP cleanup previews differ: {failures:?}"
    );
    Ok(())
}

#[tokio::test]
async fn stale_lease_refuses_rebound_mcp_cleanup() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rebind};
    let fixture = Fixture::open().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let before = fixture.rows().await?;
    let capture = fixture.pool.capture_fence();
    rebind(&owner, &fixture.pool).await?;
    let caller = fixture.caller("api_key")?;
    let args = json!({"dry_run": false});
    let cleanup = || {
        gobby_agents::mcp::call(
            &fixture.context,
            fixture.project,
            &caller,
            "gobby-worktrees",
            "cleanup_stale_worktrees",
            &args,
        )
    };
    let reply = capture.clone().scope(cleanup()).await;
    assert_eq!(fixture.rows().await?, before, "{reply:?}");
    assert!(reply.is_err() && capture.refused());
    assert_eq!(cleanup().await?["success"], true);
    assert_eq!(fixture.rows().await?[0]["status"], "abandoned");
    Ok(())
}

#[tokio::test]
async fn stale_lease_refuses_cleanup_but_allows_preview() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};
    let fixture = Fixture::open().await?;
    let shard: Value = serde_json::from_str(HTTP)?;
    let path = http_path(&shard)?;
    let cases = shard["cases"].as_array().context("HTTP cleanup cases")?;
    let cleanup = cases
        .iter()
        .find(|case| case["variant"] == "cleanup")
        .context("cleanup")?;
    let preview = cases
        .iter()
        .find(|case| case["variant"] == "default" && case["envelope"]["status"] == 200)
        .context("preview")?;
    let before = fixture.rows().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    rotate(&owner).await?;
    assert_eq!(fixture.http(path, preview).await?["status"], 200);
    let reply = fixture.http(path, cleanup).await?;
    assert_eq!(fixture.rows().await?, before, "{reply}");
    assert!(
        reply["status"].as_u64().is_some_and(|status| status >= 400),
        "{reply}"
    );
    Ok(())
}

#[tokio::test]
async fn recorded_http_cleanup_marks_only_the_stale_worktree() -> Result<()> {
    let fixture = Fixture::open().await?;
    let shard: Value = serde_json::from_str(HTTP)?;
    let path = http_path(&shard)?;
    let case = shard["cases"]
        .as_array()
        .context("HTTP cleanup cases")?
        .iter()
        .find(|case| case["variant"] == "cleanup")
        .context("cleanup case")?;
    let mut before = fixture.rows().await?;
    let actual = normalize_http_times(fixture.http(path, case).await?);
    fixture.assert_files_preserved()?;
    assert_eq!(
        actual,
        fixture.materialize(&case["envelope"])?,
        "recorded HTTP cleanup mutation differs"
    );
    let after = fixture.rows().await?;
    before[0]["status"] = case["db"]["delta"]["worktrees"]["changed"][0]["after"]["status"].clone();
    assert_ne!(after[0]["updated_at"], before[0]["updated_at"]);
    before[0]["updated_at"] = after[0]["updated_at"].clone();
    assert_eq!(
        after, before,
        "cleanup changed data outside the recorded delta"
    );

    let claims = <CheckoutsFamily as RouteFamily<()>>::route_claims(&fixture.family);
    assert!(
        claims
            .iter()
            .any(|claim| claim.matches(&Method::POST, path, false))
    );
    Ok(())
}
