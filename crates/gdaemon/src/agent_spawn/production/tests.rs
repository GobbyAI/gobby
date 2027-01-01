use super::*;

use crate::node_commands::{
    DroidMode, Sandbox, SandboxBackend, SandboxMode, SpawnMode, SpawnMonitor, SpawnWorkspace,
    WorkspaceMode,
};
use crate::nodes::agents::{state::WorkspaceRecord, workspace};
use anyhow::{Context as _, Result, ensure};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_runtime::managed::{IssueRequest, OwnerKind};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::SystemTime;

mod theme;

const DEPLOYMENT: &str = "9800000000000001";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_spawn_records_the_fork_after_the_base_moves() -> Result<()> {
    let database = tokio::task::spawn_blocking(|| -> Result<_> {
        let database = test_database()?;
        ensure!(
            database.name().is_some(),
            "expected a disposable spawn database"
        );
        Ok(database)
    })
    .await??;
    let result = exercise_spawn_base(database.url()).await;
    tokio::task::spawn_blocking(move || database.teardown()).await??;
    result
}

async fn exercise_spawn_base(url: &str) -> Result<()> {
    let pool = test_pool(url)?;
    let home = tempfile::tempdir()?;
    let source = tempfile::tempdir()?;
    let cwd = source.path().canonicalize()?;
    spawn_git(&cwd, &["init", "--initial-branch=main"])?;
    spawn_git(&cwd, &["config", "user.name", "Fixture"])?;
    spawn_git(&cwd, &["config", "user.email", "fixture@example.test"])?;
    spawn_git(&cwd, &["commit", "--allow-empty", "-m", "fork"])?;
    let fork = spawn_git(&cwd, &["rev-parse", "HEAD"])?;
    spawn_git(&cwd, &["branch", "advance-base", &fork])?;
    spawn_git(&cwd, &["commit", "--allow-empty", "-m", "advanced base"])?;
    let advanced = spawn_git(&cwd, &["rev-parse", "HEAD"])?;
    let hook = cwd.join(".git/hooks/post-checkout");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\nexec git update-ref refs/heads/advance-base {advanced}\n"),
    )?;
    // An absolute hooks directory applies from the linked checkout as well.
    let hooks = hook
        .parent()
        .and_then(Path::to_str)
        .context("fixture hooks path")?;
    spawn_git(&cwd, &["config", "core.hooksPath", hooks])?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))?;

    let (machine, project, user, run, child) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let client = pool.get().await?;
    seed_pending_run(&client, machine, project, user, run, child).await?;
    let cwd = cwd.to_str().context("fixture checkout path")?;
    let payload = SpawnPayload {
        project_name: "Synthetic".to_owned(),
        run_id: run.to_string(),
        session_id: child.to_string(),
        parent_session_id: None,
        project_id: project.to_string(),
        terminal_id: String::new(),
        agent_depth: 1,
        max_agent_depth: 5,
        workflow_name: None,
        provider: "claude".to_owned(),
        model: None,
        model_lookup: None,
        prompt: "Synthetic".to_owned(),
        prompt_transport: None,
        provider_args: Vec::new(),
        reasoning_effort: None,
        sandbox: Sandbox {
            enabled: false,
            backend: SandboxBackend::ProviderNative,
            mode: SandboxMode::Restrictive,
            allow_network: false,
            extra_read_paths: Vec::new(),
            extra_write_paths: Vec::new(),
            extra_deny_read_paths: Vec::new(),
            extra_deny_write_paths: Vec::new(),
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
            allow_git_network: false,
            allow_package_registries: false,
            allow_unix_sockets: Vec::new(),
        },
        timeout_seconds: 60,
        source_root: cwd.to_owned(),
        build_root: String::new(),
        credential_authority_roots: Vec::new(),
        external_write_roots: None,
        workspace: SpawnWorkspace {
            mode: SpawnMode::Worktree,
            path: None,
            branch_name: Some("seat".to_owned()),
            base_branch: Some("advance-base".to_owned()),
        },
        agent_name: None,
        api_base: None,
        api_token: None,
        codex_oss_provider: None,
        resume_session_id: None,
        execution_mode: None,
        code_index_preflight: None,
        task_id: None,
        extra_env: Default::default(),
        codex_config_overrides: Vec::new(),
        droid_mode: DroidMode::Exec,
        prewarm_pre_commit_store: false,
        monitor: SpawnMonitor {
            auto_enter_agent_terminals: false,
            auto_enter_agent_interval_seconds: 1,
            auto_enter_approval_prompts: false,
            init_timeout_seconds: 1,
        },
    };
    let (checkout, _) = isolation::prepare(&pool, home.path(), machine, &payload, cwd).await?;

    assert_eq!(
        spawn_git(Path::new(cwd), &["rev-parse", "advance-base"])?,
        advanced
    );
    assert_eq!(spawn_git(&checkout, &["rev-parse", "HEAD"])?, fork);
    let row = client
        .query_one("SELECT base_commit_sha FROM worktrees WHERE id=$1", &[&run])
        .await?;
    assert_eq!(
        row.get::<_, Option<String>>(0).as_deref(),
        Some(fork.as_str())
    );
    Ok(())
}

fn spawn_git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git").args(args).current_dir(repo).output()?;
    ensure!(
        output.status.success(),
        "fixture Git command failed: {args:?}"
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

#[test]
fn attaching_spawn_agent_does_not_install_a_workspace_occupancy_owner() {
    let mut extensions = Extensions::new();
    Binding::install(&mut extensions, Path::new("bootstrap.yaml"));
    assert!(extensions.get::<SpawnOccupancy>().is_none());
}

#[test]
fn attaching_spawn_agent_does_not_select_native_launches() {
    let mut extensions = Extensions::new();
    Binding::install(&mut extensions, Path::new("bootstrap.yaml"));
    assert!(
        extensions
            .get::<crate::hub_launch::native::NativeLaunches>()
            .is_none()
    );
}

#[test]
fn attaching_spawn_agent_preserves_the_existing_workspace_occupancy_owner() {
    let mut extensions = Extensions::new();
    extensions.insert(SpawnOccupancy::default());
    let owner = extensions.get::<SpawnOccupancy>().unwrap();
    Binding::install(&mut extensions, Path::new("bootstrap.yaml"));
    assert!(Arc::ptr_eq(
        &owner,
        &extensions.get::<SpawnOccupancy>().unwrap()
    ));
}

#[test]
fn the_native_host_derives_deny_roots_from_its_external_bound_bootstrap() -> Result<()> {
    let home = tempfile::tempdir()?;
    let config = tempfile::tempdir()?;
    let bound = config.path().join("daemon-fixture.yaml");
    std::fs::write(&bound, "daemon_port: 19876\nfront_door:\n  enabled: true\n")?;
    std::fs::set_permissions(&bound, std::fs::Permissions::from_mode(0o600))?;
    let loaded = crate::serve::load_enabled_bootstrap(&bound)?;
    assert_eq!(loaded.daemon_port, 19876);
    let mut extensions = Extensions::new();
    Binding::install(&mut extensions, &bound);
    let binding = extensions.get::<Binding>().unwrap();
    let roots = credential_authority_roots(home.path(), &binding.bootstrap_path)?;
    for entry in std::iter::once(bound).chain(
        [
            "capability_signing_key",
            ".capability_signing_key-staging",
            "break_glass",
            ".break_glass-staging",
        ]
        .map(|name| config.path().join(name)),
    ) {
        assert!(
            roots.iter().any(|root| Path::new(root) == entry.as_path()),
            "the bound bootstrap authority path {} is absent",
            entry.file_name().unwrap().to_string_lossy()
        );
    }
    Ok(())
}

#[test]
fn an_unavailable_bound_bootstrap_refuses_to_emit_partial_authority_roots() -> Result<()> {
    let home = tempfile::tempdir()?;
    assert!(credential_authority_roots(home.path(), &home.path().join("missing.yaml")).is_err());
    assert!(credential_authority_roots(home.path(), home.path()).is_err());
    Ok(())
}

#[tokio::test]
async fn compensation_keeps_worktree_until_login_revocation() -> Result<()> {
    let database = tokio::task::spawn_blocking(test_database).await??;
    let result = exercise_worktree_retirement(database.url()).await;
    tokio::task::spawn_blocking(move || database.teardown()).await??;
    result
}

#[tokio::test]
async fn a_launch_records_or_withdraws_its_socket_root() -> Result<()> {
    let database = tokio::task::spawn_blocking(test_database).await??;
    let result = exercise_socket_root(database.url()).await;
    tokio::task::spawn_blocking(move || database.teardown()).await??;
    result
}

async fn exercise_socket_root(url: &str) -> Result<()> {
    const ROOT: &str = "/synthetic/gobby-aaaa1111";
    let pool = test_pool(url)?;
    let [machine, project, user, run, child] = [(); 5].map(|()| Uuid::new_v4());
    let worktree = WorkspaceRecord {
        mode: WorkspaceMode::Worktree,
        path: "/synthetic/seat".into(),
        branch_name: "synthetic-seat".into(),
        base_branch: Some("main".into()),
        source_root: "/synthetic/source".into(),
        reused: false,
        created: false,
        removal_witness: None,
        stale_removal: None,
    };
    seed_worktree(&pool, machine, project, user, run, child, &worktree).await?;
    pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));

    assert!(record_socket_root(&pool, child, Some(ROOT)).await.is_some());
    assert_eq!(socket_root(&pool, child).await?.as_deref(), Some(ROOT));
    assert!(record_socket_root(&pool, child, None).await.is_some());
    assert_eq!(socket_root(&pool, child).await?, None);

    // No session holds this id, so the write fails and the launch has no plan.
    let unknown = record_socket_root(&pool, Uuid::new_v4(), Some(ROOT)).await;
    assert!(unknown.is_none(), "a failed write must refuse the launch");
    Ok(())
}

#[tokio::test]
async fn only_unfinished_local_runs_of_this_machine_hold_the_local_model() -> Result<()> {
    let database = tokio::task::spawn_blocking(test_database).await??;
    let result = exercise_local_model_use(database.url()).await;
    tokio::task::spawn_blocking(move || database.teardown()).await??;
    result
}

async fn exercise_local_model_use(url: &str) -> Result<()> {
    let pool = test_pool(url)?;
    let [machine, project, user, run, child] = [(); 5].map(|()| Uuid::new_v4());
    let client = pool.get().await?;
    seed_pending_run(&client, machine, project, user, run, child).await?;
    for (status, local, held) in [
        ("pending", false, false),
        ("pending", true, true),
        ("queued", true, true),
        ("running", true, true),
        ("success", true, false),
        ("error", true, false),
        ("cancelled", true, false),
    ] {
        client
            .execute(
                "UPDATE agent_runs SET status = $2, is_local = $3 WHERE id = $1",
                &[&run, &status, &local],
            )
            .await?;
        // The product's reader accepts the seeded row.
        gobby_agents::run_outcome::get_run_outcome(&pool, run).await?;
        assert_eq!(
            local_model_in_use(&pool, machine).await,
            held,
            "{status} {local}"
        );
        assert!(!local_model_in_use(&pool, Uuid::new_v4()).await);
    }
    // Without an answer no model may be taken away.
    let separator = if url.contains('?') { '&' } else { '?' };
    let blind = test_pool(&format!(
        "{url}{separator}options=-csearch_path%3Dpg_catalog"
    ))?;
    drop(blind.get().await?);
    assert!(local_model_in_use(&blind, machine).await);
    Ok(())
}

async fn socket_root(pool: &Pool, session: Uuid) -> Result<Option<String>> {
    Ok(pool
        .get()
        .await?
        .query_opt(
            "SELECT variables ->> '_agent_srt_socket_root' FROM session_variables
             WHERE session_id = $1",
            &[&session],
        )
        .await?
        .and_then(|row| row.get(0)))
}

fn test_database() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |fixture_url| {
            let mut client = connect_readwrite_without_grant(fixture_url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

fn test_pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-spawn-retirement-fixture".into(),
            acquire_timeout: Duration::from_secs(3),
        },
    )?))
}

/// #27386: an old agent may still work in a checkout until its exact stop is proven, so no launch
/// gets that checkout, by its ID or by its path.
#[tokio::test]
async fn a_launch_waits_for_the_proven_stop_in_its_checkout() -> Result<()> {
    use crate::agent_spawn::{checkout, request::SpawnArgs};

    const HELD: &str = "Checkout waits for the proven stop of an earlier run";
    let database = tokio::task::spawn_blocking(test_database).await??;
    let pool = test_pool(database.url())?;
    let [owner, machine, project, session] = [(); 4].map(|()| Uuid::new_v4());
    let client = pool.get().await?;
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
                VALUES ('{owner}', 'held-launch@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{machine}', 'held-launch', '{owner}');
             INSERT INTO projects (id, name) VALUES ('{project}', 'held-launch');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                VALUES ('{session}', 'held-launch', '{machine}', 'codex', '{project}');"
        ))
        .await?;

    for (table, column) in [("worktree", "worktree_id"), ("clone", "clone_id")] {
        let [checkout, neighbour, run] = [(); 3].map(|()| Uuid::new_v4());
        for id in [checkout, neighbour] {
            client
                .batch_execute(&format!(
                    "INSERT INTO {table}s (id, project_id, machine_id, branch_name, {table}_path, status)
                     VALUES ('{id}', '{project}', '{machine}', '{id}', '/held/{id}', 'active')"
                ))
                .await?;
        }
        client
            .batch_execute(&format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt,
                    status, {column})
                 VALUES ('{run}', '{machine}', '{session}', 'codex', 'fixture', 'error', '{checkout}')"
            ))
            .await?;
        for (held, stop_pending, refused) in [
            (true, true, true),
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            let mut marker = json!({
                "run_id": run,
                "machine_id": machine,
                "terminal_id": Uuid::new_v4(),
                "attempt_generation": 1,
                "expected_host_epoch": "held-host",
                "workspace_held": held,
                "terminal_stop_pending": stop_pending,
            });
            if !held {
                marker["released"] = json!({
                    "by": "fixture", "at": "2026-12-27T00:00:00Z", "reason": "fixture",
                });
            }
            client
                .execute(
                    "UPDATE agent_runs
                     SET resume_metadata_json = jsonb_build_object('remote_stop', $2::jsonb)
                     WHERE id = $1",
                    &[&run, &marker],
                )
                .await?;
            for (target, refused) in [(checkout, refused), (neighbour, false)] {
                let path = format!("/held/{target}");
                let by_id = json!({ "prompt": "fixture", column: target });
                let by_path = json!({ "prompt": "fixture", "project_path": path });
                for args in [by_id, by_path] {
                    let label = format!("{args} held={held} stop_pending={stop_pending}");
                    let args: SpawnArgs = serde_json::from_value(args)?;
                    let resolved = pool
                        .transaction(None, async |tx| {
                            checkout::resolve(
                                tx,
                                &args,
                                None,
                                &path,
                                checkout::CheckoutScope {
                                    project,
                                    machine,
                                    actor: session,
                                },
                                None,
                            )
                            .await
                        })
                        .await?;
                    match resolved {
                        Ok(found) => {
                            ensure!(!refused, "launched into a held checkout: {label}");
                            assert_eq!(found.cwd, path, "{label}");
                        }
                        Err(reason) => {
                            ensure!(refused, "refused a free checkout: {label}: {reason}");
                            assert_eq!(reason, HELD, "{label}");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

async fn exercise_worktree_retirement(url: &str) -> Result<()> {
    let pool = test_pool(url)?;
    let issuer_pool = test_pool(url)?;
    let home = tempfile::tempdir()?;
    let source = tempfile::tempdir()?;
    let source_root = source.path().to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let commands: &[&[&str]] = &[
            &["init", "--initial-branch=main"],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        ];
        for args in commands {
            ensure!(
                Command::new("git")
                    .args(*args)
                    .current_dir(&source_root)
                    .output()?
                    .status
                    .success(),
                "could not initialize the fixture repository"
            );
        }
        Ok(())
    })
    .await??;
    let mut worktree = WorkspaceRecord {
        mode: WorkspaceMode::Worktree,
        path: home.path().join("owned-seat"),
        branch_name: "synthetic-seat".into(),
        base_branch: Some("main".into()),
        source_root: source.path().to_owned(),
        reused: false,
        created: false,
        removal_witness: None,
        stale_removal: None,
    };
    workspace::create(&worktree).await?;
    workspace::observe_created(&mut worktree).await;
    assert!(worktree.removal_witness.is_some());
    let (machine, project, user, run, child) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    seed_worktree(&pool, machine, project, user, run, child, &worktree).await?;
    pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    issuer_pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    let credentials = managed_credentials_for_home(
        Arc::clone(&issuer_pool),
        url.to_owned(),
        machine,
        home.path(),
    );
    let login = credentials
        .issue(IssueRequest {
            managed_execution_id: run,
            owner_kind: OwnerKind::AgentRun,
            session_id: child,
            agent_run_id: Some(run),
            expires_at: SystemTime::now() + Duration::from_secs(300),
            requested_project_path: None,
        })
        .await?;
    pool.get()
        .await?
        .execute(
            "UPDATE agent_runs SET status = 'error' WHERE id = $1",
            &[&run],
        )
        .await?;

    issuer_pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    compensate_spawn(&pool, &credentials, machine, run, true).await;
    let kept = worktree.path.is_dir() && worktree_registered(&pool, run).await?;
    let login_kept = credentials.live_binding_generation(run).await?.is_some();

    issuer_pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    compensate_spawn(&pool, &credentials, machine, run, true).await;
    assert!(login_kept, "fixture did not withhold credential revocation");
    assert!(kept, "worktree was removed before credential retirement");
    assert!(!worktree.path.exists());
    assert!(!worktree_registered(&pool, run).await?);
    assert!(credentials.live_binding_generation(run).await?.is_none());
    assert!(!login.bootstrap_path.exists());
    Ok(())
}

async fn seed_worktree(
    pool: &Pool,
    machine: Uuid,
    project: Uuid,
    user: Uuid,
    run: Uuid,
    child: Uuid,
    worktree: &WorkspaceRecord,
) -> Result<()> {
    let client = pool.get().await?;
    seed_pending_run(&client, machine, project, user, run, child).await?;
    client
        .execute(
            "INSERT INTO worktrees (id, machine_id, project_id, branch_name, base_branch,
                                    worktree_path, agent_session_id, status)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'active')",
            &[
                &run,
                &machine,
                &project,
                &worktree.branch_name,
                &worktree.base_branch,
                &worktree.path.to_str().unwrap(),
                &child,
            ],
        )
        .await?;
    client
        .execute(
            "UPDATE agent_runs SET worktree_id = $1, resume_metadata_json = $2 WHERE id = $1",
            &[&run, &json!({"owned_isolation": worktree})],
        )
        .await?;
    Ok(())
}

async fn seed_pending_run(
    client: &tokio_postgres::Client,
    machine: Uuid,
    project: Uuid,
    user: Uuid,
    run: Uuid,
    child: Uuid,
) -> Result<()> {
    let parent = Uuid::new_v4();
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
                VALUES ('{user}', 'isolation@example.test', 'Synthetic', 'unused');
             INSERT INTO machines (id, owner_user_id) VALUES ('{machine}', '{user}');
             INSERT INTO projects (id, name) VALUES ('{project}', 'spawn-isolation-fixture');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                VALUES ('{child}', 'fixture-seat', '{machine}', 'claude', '{project}', 1, 'active'),
                       ('{parent}', 'fixture-parent', '{machine}', 'claude', '{project}', 2, 'active');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                    provider, prompt, status, resume_metadata_json)
                VALUES ('{run}', '{machine}', '{parent}', '{child}',
                        'claude', 'Synthetic', 'pending', '{{}}'::jsonb);
             UPDATE sessions SET agent_run_id = '{run}' WHERE id = '{child}';
             INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                VALUES ('{DEPLOYMENT}', 1, 'synthetic');"
        ))
        .await?;
    Ok(())
}

async fn worktree_registered(pool: &Pool, run: Uuid) -> Result<bool> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM worktrees WHERE id = $1)",
            &[&run],
        )
        .await?
        .get(0))
}
