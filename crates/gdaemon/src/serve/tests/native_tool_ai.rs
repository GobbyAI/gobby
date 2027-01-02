use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::{Json, Router, routing::post};
use gobby_ai::AiState;
use gobby_ai::providers::usage::{
    Clock, ComponentState, QuotaComponent, QuotaObservation, SystemClock, UsageWindow,
    component_key,
};
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::grant::deployment_token;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_source::merge::MergeResolver;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, time::timeout};
use uuid::Uuid;

use super::serving_owner::with_hub;
use crate::family_start::{ActiveConfigSource, PrepareInputs, prepare};
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::registry_hook::{ServeDeps, TemplatesHome, registry_with_broker};
use crate::serve::ai;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

const PROVIDER: &str = "fixture-quota";
const MODEL_ANSWER: &str = "resolved by the installed AI service";
const OVERRIDE_ANSWER: &str = "resolved by the explicit fixture resolver";

fn registry(pool: &Arc<Pool>, home: &Path, extensions: &mut Extensions) -> Result<ToolRegistry> {
    extensions.insert(TemplatesHome(home.to_owned()));
    Ok(registry_with_broker(
        &mut ServeDeps {
            pool: Arc::clone(pool),
            services: extensions,
            composer_release: None,
            worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
        },
        BroadcastBroker::default(),
        Vec::new(),
        Vec::new(),
    )?)
}

async fn start(
    pool: &Arc<Pool>,
    home: &Path,
    extensions: Extensions,
    epoch_source: &Arc<dyn crate::family_start::ConfigEpochSource>,
) -> Result<FamilyContext> {
    let started = prepare(PrepareInputs {
        serve_pool: Some(Arc::clone(pool)),
        home: home.to_owned(),
        routes: BTreeMap::new(),
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        epoch_source: Arc::clone(epoch_source),
        cpu_count: 4,
        families: Vec::new(),
        extensions,
        startup: None,
    })
    .await
    .map_err(|error| anyhow::anyhow!("prepare native tool services: {error:?}"))?;
    Ok(started.ctx)
}

async fn seed_machine(pool: &Pool, machine: Uuid) -> Result<Uuid> {
    let user = Uuid::new_v4();
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'ai-start@example.test', 'Fixture', 'fixture')",
            &[&user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    Ok(user)
}

#[test]
fn serial_db_metrics_reads_quota_from_ai_installed_after_registry_creation() {
    with_hub(async |pool, machine| {
        let (before, after, seeded) = metrics_quota_replies(pool, machine).await.unwrap();
        assert_eq!(before["state"], "unknown", "{before}");
        assert_eq!(seeded["state"], "available");
        assert_eq!(after, seeded, "registry did not use the late quota service");
    });
}

async fn metrics_quota_replies(pool: Arc<Pool>, machine: Uuid) -> Result<(Value, Value, Value)> {
    let user = seed_machine(&pool, machine).await?;
    let home = tempfile::tempdir()?;
    let mut extensions = Extensions::new();
    let registry = registry(&pool, home.path(), &mut extensions)?;
    let caller = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: user.to_string(),
        }),
        ..ToolContext::default()
    };
    let args = json!({ "provider": PROVIDER });
    let before = registry
        .call(
            "gobby-metrics",
            "get_provider_capacity",
            caller.clone(),
            args.clone(),
        )
        .await?;
    let source = ai::install_native(
        &mut extensions,
        &pool,
        home.path(),
        Some(&machine.to_string()),
    )?;
    let context = start(&pool, home.path(), extensions, &source).await?;
    let ai = context
        .extension::<Arc<AiState>>()
        .context("native AI state")?;
    let usage = ai
        .as_ref()
        .provider_usage()
        .context("native quota service")?;
    let seeded = usage
        .observe(&QuotaObservation {
            provider: PROVIDER.into(),
            source_version: "startup-fixture".into(),
            components: vec![QuotaComponent {
                key: component_key(PROVIDER, "account", "daily", "fixture"),
                provider: PROVIDER.into(),
                limit_id: "daily".into(),
                scope: "account".into(),
                scope_known: true,
                state: ComponentState::Available,
                source_observed_at: SystemClock.now(),
                occurrence: "fixture".into(),
                resets_at: None,
                window: Some(UsageWindow {
                    label: "Daily".into(),
                    used: 3.0,
                    limit: 10.0,
                    unit: "requests".into(),
                    resets_at: None,
                }),
                verified_recovery: false,
                metadata: Default::default(),
            }],
        })
        .await?;
    let after = registry
        .call("gobby-metrics", "get_provider_capacity", caller, args)
        .await?;
    Ok((before, after, seeded.to_json()))
}

struct ExplicitResolver;

impl MergeResolver for ExplicitResolver {
    fn resolve(&self, _prompt: String) -> BoxFut<'_, Option<String>> {
        Box::pin(async { Some(OVERRIDE_ANSWER.into()) })
    }
}

#[test]
fn serial_db_merge_uses_ai_installed_after_registry_creation() -> Result<()> {
    let repo = divergent_checkout()?;
    with_hub(async |pool, machine| {
        let (reply, resolved) = merge_start(pool, machine, repo.path(), true, None)
            .await
            .unwrap();
        assert_full_file_reply(&reply);
        assert_eq!(resolved.as_deref().map(str::trim), Some(MODEL_ANSWER));
    });
    Ok(())
}

#[test]
fn serial_db_merge_keeps_an_explicit_resolver_over_late_ai() -> Result<()> {
    let repo = divergent_checkout()?;
    with_hub(async |pool, machine| {
        let (reply, resolved) = merge_start(
            pool,
            machine,
            repo.path(),
            true,
            Some(Arc::new(ExplicitResolver)),
        )
        .await
        .unwrap();
        assert_full_file_reply(&reply);
        assert_eq!(resolved.as_deref().map(str::trim), Some(OVERRIDE_ANSWER));
    });
    Ok(())
}

#[test]
fn serial_db_merge_requests_human_review_without_ai_or_explicit_resolver() -> Result<()> {
    let repo = divergent_checkout()?;
    with_hub(async |pool, machine| {
        let (reply, resolved) = merge_start(pool, machine, repo.path(), false, None)
            .await
            .unwrap();
        assert_eq!(reply["tier"], "human_review", "{reply}");
        assert_eq!(reply["needs_human_review"], true, "{reply}");
        assert_eq!(reply["resolved_files"], json!([]));
        assert!(resolved.is_none());
    });
    Ok(())
}

fn assert_full_file_reply(reply: &Value) {
    assert_eq!(reply["tier"], "full_file_ai", "{reply}");
    assert_eq!(reply["needs_human_review"], false, "{reply}");
    assert_eq!(reply["resolved_files"], json!(["conflict.txt"]));
}

async fn merge_start(
    pool: Arc<Pool>,
    machine: Uuid,
    repo: &Path,
    install_ai: bool,
    resolver: Option<Arc<dyn MergeResolver>>,
) -> Result<(Value, Option<String>)> {
    let home = tempfile::tempdir()?;
    let home = home.path().canonicalize()?;
    fs::write(home.join("machine_id"), machine.to_string())?;
    let user = seed_machine(&pool, machine).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (caller, worktree) =
        seed_merge(&pool, &home, repo, machine, user, listener.local_addr()?).await?;
    let mut extensions = Extensions::new();
    if let Some(resolver) = resolver {
        extensions.insert(resolver);
    }
    let registry = registry(&pool, &home, &mut extensions)?;
    let source = if install_ai {
        ai::install_native(&mut extensions, &pool, &home, Some(&machine.to_string()))?
    } else {
        Arc::new(ActiveConfigSource {
            pool: Arc::clone(&pool),
            token: deployment_token(&home),
        })
    };
    // Serve keeps the source alive for the config poller. Native transport refuses a closed watch.
    let context = start(&pool, &home, extensions, &source).await?;
    assert_eq!(
        context.config_epoch().revision,
        1,
        "load the fixture AI configuration"
    );
    if install_ai {
        ensure!(
            context
                .extension::<Arc<AiState>>()
                .and_then(|state| state.config())
                .is_some(),
            "publish the validated fixture AI snapshot"
        );
    }

    let app = Router::new().route(
        "/v1/chat/completions",
        post(async |Json(body): Json<Value>| {
            assert_eq!(body["model"], "fixture-model");
            Json(json!({ "choices": [{ "message": { "content": MODEL_ANSWER } }] }))
        }),
    );
    let args = json!({
        "worktree_id": worktree,
        "source_branch": "main",
        "target_branch": "topic",
        "strategy": "full_file",
    });
    let request = registry.call("gobby-merge", "merge_start", caller, args);
    let capture = pool.capture_fence();
    let reply = capture
        .scope(timeout(Duration::from_secs(15), async {
            tokio::select! {
                reply = request => reply,
                _ = axum::serve(listener, app) => panic!("the local resolver stopped early"),
            }
        }))
        .await??;
    let resolution = Uuid::parse_str(reply["resolution_id"].as_str().context("resolution ID")?)?;
    let resolved = pool
        .get()
        .await?
        .query_one(
            "SELECT resolved_content FROM merge_conflicts WHERE resolution_id = $1 AND file_path = 'conflict.txt'",
            &[&resolution],
        )
        .await?
        .get(0);
    Ok((reply, resolved))
}

async fn seed_merge(
    pool: &Pool,
    home: &Path,
    repo: &Path,
    machine: Uuid,
    user: Uuid,
    endpoint: std::net::SocketAddr,
) -> Result<(ToolContext, Uuid)> {
    let project = Uuid::new_v4();
    let session = Uuid::new_v4();
    let worktree = Uuid::new_v4();
    let root = repo.canonicalize()?;
    let root = root.to_str().context("UTF-8 checkout path")?;
    let token = deployment_token(home);
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'native-tool-ai-fixture')",
            &[&project],
        )
        .await?;
    client.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES ($1, $2, $3, 'codex', $4, 'active')",
        &[&session, &session.to_string(), &machine, &project],
    ).await?;
    client.execute(
        "INSERT INTO worktrees (id, project_id, machine_id, worktree_path, branch_name, base_branch, agent_session_id, status) VALUES ($1, $2, $3, $4, 'main', 'main', $5, 'active')",
        &[&worktree, &project, &machine, &root, &session],
    ).await?;
    client.execute("INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'fixture')", &[&token]).await?;
    let state = json!({
        "desired_values": {},
        "active_values": {
            "ai.generation.endpoints.synthetic.api_base": format!("http://{endpoint}/v1"),
            "ai.generation.endpoints.synthetic.model": "fixture-model",
            "ai.generation.endpoints.synthetic.protocol": "openai-compatible",
            "ai.generation.profile_defaults.feature_low": [],
            "ai.generation.profile_defaults.feature_mid": [],
            "ai.generation.profile_defaults.feature_high": [],
            "merge_resolution.profile": "feature_low",
            "merge_resolution.candidates": ["endpoint:synthetic/fixture-model"],
        },
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    });
    client.execute("INSERT INTO config_active_state (deployment_token, revision, state) VALUES ($1, 1, $2::text::jsonb)", &[&token, &state.to_string()]).await?;
    pool.rebind_fence(WriteFence::new(&token, 1));
    Ok((
        ToolContext {
            session_id: Some(session.to_string()),
            project_id: Some(project.to_string()),
            caller_machine: Some(machine.to_string()),
            caller: Some(ToolCaller::Session {
                session_id: session.to_string(),
                project_id: project.to_string(),
                user_id: Some(user.to_string()),
            }),
            ..ToolContext::default()
        },
        worktree,
    ))
}

fn divergent_checkout() -> Result<TempDir> {
    let repo = tempfile::tempdir()?;
    let root = repo.path();
    git(root, &["init", "-b", "main"])?;
    git(root, &["config", "user.email", "merge@example.test"])?;
    git(root, &["config", "user.name", "Merge fixture"])?;
    git(root, &["config", "commit.gpgsign", "false"])?;
    let path = root.join("conflict.txt");
    fs::write(&path, "base\n")?;
    git(root, &["add", "conflict.txt"])?;
    git(root, &["commit", "-m", "base"])?;
    git(root, &["switch", "-c", "topic"])?;
    fs::write(&path, "theirs\n")?;
    git(root, &["commit", "-am", "topic"])?;
    git(root, &["switch", "main"])?;
    fs::write(&path, "ours\n")?;
    git(root, &["commit", "-am", "main"])?;
    Ok(repo)
}

fn git(root: &Path, args: &[&str]) -> Result<()> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let output = run_git(root, &args, None, Duration::from_secs(10))?;
    ensure!(
        output.status == GitExit::Code(0),
        "Git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}

#[test]
fn serial_db_production_registry_registers_the_eight_python_cron_tools() {
    with_hub(async |pool, _| {
        let home = tempfile::tempdir().unwrap();
        let mut extensions = Extensions::new();
        extensions.insert(crate::mcp::in_process::cron::CronTools);
        let registry = registry(&pool, home.path(), &mut extensions).unwrap();
        let names = registry
            .tools("gobby-cron")
            .map(|tool| tool.name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            names,
            std::collections::BTreeSet::from([
                "create_cron_job",
                "delete_cron_job",
                "get_cron_job",
                "get_cron_run_output",
                "list_cron_jobs",
                "list_cron_runs",
                "run_cron_job",
                "toggle_cron_job",
                "update_cron_job",
            ]),
        );
        let jobs = registry.tool("gobby-cron", "list_cron_jobs").unwrap();
        let job_fields = jobs.input_schema()["properties"].as_object().unwrap();
        assert_eq!(
            job_fields
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["project_id", "enabled", "limit", "cursor"])
        );
        assert_eq!(job_fields["limit"]["default"], 50);
        assert_eq!(job_fields["limit"]["minimum"], 1);
        assert_eq!(job_fields["limit"]["maximum"], 200);
        let history = registry.tool("gobby-cron", "list_cron_runs").unwrap();
        let history_fields = history.input_schema()["properties"].as_object().unwrap();
        assert_eq!(
            history_fields
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["job_id", "limit"])
        );
        assert_eq!(history_fields["limit"]["default"], 20);
        assert_eq!(history.input_schema()["required"], json!(["job_id"]));
    });
}
