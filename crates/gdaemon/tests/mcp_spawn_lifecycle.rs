//! Spawn fences, cancellation, and definitive cleanup.

use std::sync::atomic::Ordering;

use anyhow::Context as _;
use tokio::sync::{Notify, watch};

use super::*;

const OTHER_USER: &str = "94000000-0000-4000-8000-000000000002";

#[derive(Default)]
pub(super) struct Pause {
    pub(super) entered: Notify,
    pub(super) release: Notify,
    pub(super) returned: Notify,
}

async fn notified(notify: &Notify) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), notify.notified()).await?;
    Ok(())
}

async fn refused(capture: &gobby_core::postgres_pool::FenceCapture) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !capture.refused() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

#[test]
fn a_stale_host_does_not_dispatch_an_admitted_background_launch() -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, io, binding, _| {
        let mut args = spawn_arguments();
        args["task_id"] = json!(TASK);
        let capture = pool.capture_fence();
        let answer = capture
            .clone()
            .scope(call(registry, PARENT, args.clone()))
            .await?;
        assert_eq!(answer["status"], "starting");
        let run = read_id(&answer, "run_id");
        let old_child = read_id(&answer, "child_session_id");
        // The fixture runs on one thread. The starting reply follows enqueueing
        // without yielding, so the fence can be revoked before dispatch is polled.
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        binding.send_replace(None);
        pool.revoke_fence();
        store_epoch(pool, 2).await?;
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        refused(&capture).await?;
        assert_eq!(run_status(pool, run).await?, "pending");
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        assert_eq!(receipt_count(pool, run).await?, 0);
        assert_eq!(task_owner(pool).await?.to_string(), PARENT);

        // The successor lease owns settlement after authoritative host absence.
        let new_io = Arc::new(FakeIo {
            absent_run: Some(run),
            ..FakeIo::default()
        });
        binding.send_replace(Some(test_host(pool, &new_io)?));
        let retry = call(registry, PARENT, args).await?;
        assert_eq!(retry["success"], true);
        let new_run = read_id(&retry, "run_id");
        assert_ne!(new_run, run);
        wait_for_status(pool, new_run, "running").await?;
        assert_eq!(new_io.absence_checks.load(Ordering::SeqCst), 1);
        assert_eq!(new_io.hub.load(Ordering::SeqCst), 1);
        assert_eq!(run_status(pool, run).await?, "cancelled");
        assert_eq!(*new_io.compensated_run.lock().unwrap(), Some((run, false)));
        let old_mutex = pool
            .get()
            .await?
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM task_dispatch_mutex WHERE run_id = $1)",
                &[&run],
            )
            .await?;
        assert!(!old_mutex.get::<_, bool>(0));
        assert_eq!(task_owner(pool).await?, read_id(&retry, "child_session_id"));
        assert_ne!(task_owner(pool).await?, old_child);
        assert_eq!(receipt_count(pool, run).await?, 0);
        Ok(())
    })
}

#[test]
fn a_lease_keeps_an_uncertain_login_and_retries_proven_absence_after_restart() -> Result<()> {
    use gobby_runtime::managed::{IssueRequest, OwnerKind};
    use gobby_runtime::managed_credentials_for_home;
    use std::time::SystemTime;

    let launch = Arc::new(Pause::default());
    fixture_with_binding(
        FakeIo {
            launch_pause: Some(Arc::clone(&launch)),
            ..FakeIo::default()
        },
        async |pool, registry, _, binding, database_url| {
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            args["cleanup_isolation_on_failure"] = json!(true);
            let first = call(registry, PARENT, args.clone()).await?;
            let run = read_id(&first, "run_id");
            let child = read_id(&first, "child_session_id");
            notified(&launch.entered).await?;

            let home = tempfile::tempdir()?;
            let issuer = Arc::new(managed_credentials_for_home(
                Arc::clone(pool),
                database_url.to_owned(),
                MACHINE.parse()?,
                home.path(),
            ));
            let login = issuer
                .issue(IssueRequest {
                    managed_execution_id: run,
                    owner_kind: OwnerKind::AgentRun,
                    session_id: child,
                    agent_run_id: Some(run),
                    expires_at: SystemTime::now() + Duration::from_secs(300),
                    requested_project_path: None,
                })
                .await?;
            assert!(role_can_login(pool, &login.role_name).await?);

            binding.send_replace(None);
            pool.revoke_fence();
            store_epoch(pool, 2).await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
            let uncertain = Arc::new(FakeIo {
                uncertain_run: Some(run),
                credentials: Some(Arc::clone(&issuer)),
                ..FakeIo::default()
            });
            binding.send_replace(Some(test_host(pool, &uncertain)?));
            assert_eq!(
                call(registry, PARENT, args.clone()).await?["success"],
                false
            );
            assert_eq!(run_status(pool, run).await?, "pending");
            assert!(role_can_login(pool, &login.role_name).await?);
            assert!(login.bootstrap_path.exists());

            binding.send_replace(None);
            pool.revoke_fence();
            store_epoch(pool, 3).await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 3));
            let successor = Arc::new(FakeIo {
                absent_run: Some(run),
                credentials: Some(Arc::clone(&issuer)),
                revoke_unavailable: true,
                ..FakeIo::default()
            });
            binding.send_replace(Some(test_host(pool, &successor)?));
            let _ = call(registry, PARENT, args.clone()).await?;
            let retirement_phase = async || -> Result<Option<String>> {
                Ok(pool
                    .get()
                    .await?
                    .query_one(
                        "SELECT resume_metadata_json->>'native_spawn_phase'
                     FROM agent_runs WHERE id = $1",
                        &[&run],
                    )
                    .await?
                    .get(0))
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut poll = tokio::time::interval(Duration::from_millis(25));
                loop {
                    poll.tick().await;
                    if successor.revoke_needs_retry.load(Ordering::SeqCst)
                        && retirement_phase().await?.as_deref() == Some("retire")
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await
            .context("the failed revoke was not recorded")??;
            assert_eq!(run_status(pool, run).await?, "cancelled");
            assert!(role_can_login(pool, &login.role_name).await?);
            assert_eq!(successor.cleanup_count.load(Ordering::SeqCst), 0);

            binding.send_replace(None);
            pool.revoke_fence();
            store_epoch(pool, 4).await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 4));
            let restarted = Arc::new(FakeIo {
                credentials: Some(Arc::clone(&issuer)),
                ..FakeIo::default()
            });
            binding.send_replace(Some(test_host(pool, &restarted)?));
            let _ = call(registry, PARENT, args).await?;
            let retired = tokio::time::timeout(Duration::from_secs(10), async {
                let mut poll = tokio::time::interval(Duration::from_millis(25));
                loop {
                    poll.tick().await;
                    if !role_can_login(pool, &login.role_name).await?
                        && !login.bootstrap_path.exists()
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await;
            if retired.is_err() {
                let phase = retirement_phase().await?;
                let stands = role_can_login(pool, &login.role_name).await?;
                let bootstrap_exists = login.bootstrap_path.exists();
                issuer
                    .revoke(run, None, "synthetic-fixture-cleanup")
                    .await?;
                anyhow::bail!(
                    "retirement did not finish: phase {phase:?}, role can login {stands}, bootstrap exists {bootstrap_exists}"
                );
            }
            retired??;
            assert!(
                !role_can_login(pool, &login.role_name).await?,
                "the retired attempt's role still accepts logins"
            );
            assert!(!login.bootstrap_path.exists());
            Ok(())
        },
    )
}

async fn role_can_login(pool: &Pool, role: &str) -> Result<bool> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname = $1 AND rolcanlogin)",
            &[&role],
        )
        .await?
        .get(0))
}

#[test]
fn removing_and_replacing_the_spawn_host_cannot_reauthorize_old_health_work() -> Result<()> {
    let health = Arc::new(Pause::default());
    fixture_with_binding(
        FakeIo {
            dead_after_launch: true,
            health_pause: Some(Arc::clone(&health)),
            ..FakeIo::default()
        },
        async |pool, registry, io, binding, _| {
            let capture = pool.capture_fence();
            let answer = capture
                .clone()
                .scope(call(registry, PARENT, spawn_arguments()))
                .await?;
            assert_eq!(answer["success"], true);
            let run = read_id(&answer, "run_id");
            notified(&health.entered).await?;
            assert_eq!(run_status(pool, run).await?, "running");

            binding.send_replace(None);
            pool.revoke_fence();
            let answer = registry
                .call(
                    "gobby-agents",
                    "spawn_agent",
                    context(PARENT),
                    spawn_arguments(),
                )
                .await;
            assert!(
                matches!(answer, Err(ToolError::Failed { code, .. }) if code == "native_spawn_unavailable")
            );
            store_epoch(pool, 2).await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
            let new_io = Arc::new(FakeIo::default());
            binding.send_replace(Some(test_host(pool, &new_io)?));
            let new_answer = call(registry, PARENT, spawn_arguments()).await?;
            assert_eq!(new_answer["success"], true);
            let new_run = read_id(&new_answer, "run_id");
            wait_for_status(pool, new_run, "running").await?;

            health.release.notify_one();
            notified(&health.returned).await?;
            refused(&capture).await?;
            assert_eq!(run_status(pool, run).await?, "running");
            assert_eq!(io.health_checks.load(Ordering::SeqCst), 2);
            assert_eq!(new_io.hub.load(Ordering::SeqCst), 1);
            Ok(())
        },
    )
}

#[test]
fn accepted_remote_launch_replays_the_recorded_pending_result() -> Result<()> {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/agents_launch/cases/remote_spawn.json"
    ))?;
    let expected = recorded["cases"]
        .as_array()
        .expect("remote spawn cases")
        .iter()
        .find(|case| case["id"] == "remote-spawn-routes-one-frame")
        .expect("remote accepted case")["expect"]["result"]
        .clone();
    fixture(FakeIo::default(), async |pool, registry, io| {
        let mut args = spawn_arguments();
        args["machine"] = json!(NODE);
        let answer = call(registry, PARENT, args).await?;
        let mut expected = expected;
        for field in ["run_id", "child_session_id", "terminal_id"] {
            expected[field] = json!(read_id(&answer, field));
        }
        assert_eq!(answer, expected);
        let run = read_id(&answer, "run_id");
        assert_eq!(run_status(pool, run).await?, "pending");
        assert_eq!(io.node.load(Ordering::SeqCst), 1);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        Ok(())
    })
}

#[test]
fn a_remote_spawn_carries_the_bound_bootstrap_roots_from_the_hub() -> Result<()> {
    let home = tempfile::tempdir()?;
    let bound_dir = tempfile::tempdir()?;
    assert!(!bound_dir.path().starts_with(home.path()));
    let bound_credential_roots = [
        "custom-daemon.yaml",
        "capability_signing_key",
        ".capability_signing_key-staging",
        "break_glass",
        ".break_glass-staging",
    ]
    .map(|entry| bound_dir.path().join(entry).to_string_lossy().into_owned())
    .to_vec();
    fixture(
        FakeIo {
            bound_credential_roots,
            ..FakeIo::default()
        },
        async |_, registry, io| {
            let mut args = spawn_arguments();
            args["machine"] = json!(NODE);
            assert_eq!(call(registry, PARENT, args).await?["success"], true);
            let received = io.received_credential_roots.lock().unwrap();
            for root in &io.bound_credential_roots {
                assert!(received.contains(root));
            }
            Ok(())
        },
    )
}

#[test]
fn a_remote_spawn_carries_the_daemon_sandbox_policy() -> Result<()> {
    let settings = Map::from_iter([
        (
            "agent_sandbox.extra_deny_read_paths".into(),
            json!(["/fixture/private"]),
        ),
        (
            "agent_sandbox.allowed_domains".into(),
            json!(["fixture.example"]),
        ),
    ]);
    fixture(
        FakeIo {
            sandbox_settings: Some(Arc::new(settings)),
            ..FakeIo::default()
        },
        async |_, registry, io| {
            let mut args = spawn_arguments();
            args["machine"] = json!(NODE);
            assert_eq!(call(registry, PARENT, args).await?["success"], true);
            let sandbox = io.received_sandbox.lock().unwrap();
            let sandbox = sandbox.as_ref().unwrap();
            assert!(sandbox.enabled);
            assert!(!sandbox.allow_network);
            assert_eq!(sandbox.extra_deny_read_paths, ["/fixture/private"]);
            assert_eq!(sandbox.allowed_domains, ["fixture.example"]);
            Ok(())
        },
    )
}

#[test]
fn expired_local_resume_reuses_the_recorded_child_session() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let client = pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET status = 'expired', workspace_path = p.root_path
             FROM project_checkouts p WHERE sessions.id = $1::text::uuid
             AND p.machine_id = sessions.machine_id AND p.project_id = sessions.project_id",
                &[&CALLER],
            )
            .await?;
        client.execute(
            "UPDATE agent_runs SET status = 'cancelled' WHERE child_session_id = $1::text::uuid",
            &[&CALLER],
        ).await?;
        drop(client);

        let mut args = spawn_arguments();
        args["resume_session_id"] = json!(CALLER);
        let answer = call(registry, PARENT, args).await?;
        assert_eq!(answer["success"], true);
        assert_eq!(answer["child_session_id"], CALLER);
        let run = read_id(&answer, "run_id");
        wait_for_status(pool, run, "running").await?;
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT agent_run_id, external_id FROM sessions WHERE id = $1::text::uuid",
                &[&CALLER],
            )
            .await?;
        assert_eq!(row.get::<_, Uuid>(0), run);
        assert_eq!(row.get::<_, String>(1), "spawn-caller");
        assert_eq!(io.hub.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[test]
fn external_write_grant_requires_absolute_paths_and_records_the_asserting_root() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let before = launch_rows(pool).await?;
        let mut args = spawn_arguments();
        args["write_paths_reason"] = json!("Synthetic fixture output");
        args["extra_write_paths"] = json!(["relative/outside"]);
        let refusal = call(registry, PARENT, args.clone()).await?;
        assert_eq!(refusal["success"], false);
        assert!(
            refusal["error"]
                .as_str()
                .expect("path refusal")
                .contains("absolute")
        );
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);

        let output = tempfile::tempdir()?;
        let root = output.path().canonicalize()?;
        let root = root.to_str().expect("fixture path");
        args["extra_write_paths"] = json!([root]);
        let answer = call(registry, PARENT, args).await?;
        assert_eq!(answer["success"], true);
        let grant = &answer["external_write_grant"];
        assert_eq!(grant["asserting_session_id"], PARENT);
        assert_eq!(grant["canonical_roots"], json!([root]));
        assert_eq!(grant["reason"], "Synthetic fixture output");
        let run = read_id(&answer, "run_id");
        wait_for_status(pool, run, "running").await?;
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT resume_metadata_json->'external_write_grant' FROM agent_runs WHERE id = $1",
                &[&run],
            )
            .await?;
        assert_eq!(row.get::<_, Value>(0), *grant);
        let payload = io.payloads.lock().unwrap().last().cloned();
        let payload = payload.expect("a launch payload");
        assert_eq!(payload.external_write_roots, Some(vec![root.to_owned()]));
        Ok(())
    })
}

/// The lease of another run refuses a spawn until it expires. The started run then keeps its own.
#[test]
fn a_started_run_keeps_its_task_lease_and_an_expired_one_blocks_no_spawn() -> Result<()> {
    use gobby_tasks::write::dispatch_mutex::{DispatchLease, acquire_dispatch_lease_in};

    fixture(FakeIo::default(), async |pool, registry, _| {
        let other = read_id(&call(registry, PARENT, spawn_arguments()).await?, "run_id");
        wait_for_status(pool, other, "running").await?;
        let mut args = spawn_arguments();
        args["task_id"] = json!(TASK);
        let mut answer = Value::Null;
        for (age, admitted) in [(0, false), (601, true)] {
            pool.transaction(None, async |tx| {
                acquire_dispatch_lease_in(
                    tx,
                    &DispatchLease {
                        task_id: TASK.parse()?,
                        holder: "synthetic-holder",
                        action_kind: "spawn_agent",
                        run_id: other,
                        now: chrono::Utc::now() - chrono::TimeDelta::seconds(age),
                        ttl: chrono::TimeDelta::seconds(600),
                    },
                )
                .await?
                .map_err(|_| anyhow::anyhow!("the fixture lease was refused"))
            })
            .await?;
            answer = call(registry, PARENT, args.clone()).await?;
            assert_eq!(answer["success"], admitted, "lease age {age}: {answer}");
        }
        let run = read_id(&answer, "run_id");
        wait_for_status(pool, run, "running").await?;
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT m.run_id, r.resume_metadata_json ->> 'spawn_lease_run_id',
                        m.lease_until > now()
                 FROM task_dispatch_mutex m JOIN agent_runs r ON r.id = $1
                 WHERE m.task_id = $2::text::uuid",
                &[&run, &TASK],
            )
            .await?;
        assert_eq!(row.get::<_, Option<Uuid>>(0), Some(run));
        assert_eq!(row.get::<_, Option<String>>(1), Some(run.to_string()));
        assert!(row.get::<_, bool>(2));
        Ok(())
    })
}

#[test]
fn hub_refusal_settles_the_attempt_and_keeps_the_parent_claim() -> Result<()> {
    fixture(
        FakeIo {
            hub_refuses: true,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            let answer = call(registry, PARENT, args).await?;
            let run = read_id(&answer, "run_id");
            wait_for_status(pool, run, "error").await?;
            let row = tokio::time::timeout(Duration::from_secs(3), async {
                let mut poll = tokio::time::interval(Duration::from_millis(10));
                loop {
                    poll.tick().await;
                    if let Some(row) = pool.get().await?.query_opt(
                        "SELECT r.error, t.claimed_by_session_id,
                                EXISTS(SELECT 1 FROM task_dispatch_mutex WHERE run_id = r.id),
                                EXISTS(SELECT 1 FROM terminals WHERE agent_run_id = r.id AND state <> 'exited')
                         FROM agent_runs r JOIN tasks t ON t.id = r.task_id WHERE r.id = $1
                           AND NOT r.resume_metadata_json ? 'native_spawn_phase'",
                        &[&run],
                    ).await? {
                        break Ok::<_, anyhow::Error>(row);
                    }
                }
            }).await.context("launch retirement did not finish")??;
            let error: String = row.get(0);
            assert!(!error.contains("Synthetic prompt."));
            assert_eq!(row.get::<_, Uuid>(1).to_string(), PARENT);
            assert!(!row.get::<_, bool>(2));
            assert!(!row.get::<_, bool>(3));
            assert_eq!(receipt_count(pool, run).await?, 0);
            assert_eq!(io.hub.load(Ordering::SeqCst), 1);
            notified(&io.compensation_finished).await?;
            assert_eq!(*io.compensated_run.lock().unwrap(), Some((run, false)));
            Ok(())
        },
    )
}

#[test]
fn dropping_the_caller_after_admission_still_settles_the_remote_attempt() -> Result<()> {
    let launch = Arc::new(Pause::default());
    fixture(
        FakeIo {
            launch_pause: Some(Arc::clone(&launch)),
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let mut args = spawn_arguments();
            args["machine"] = json!(NODE);
            args["task_id"] = json!(TASK);
            {
                let mut pending = Box::pin(call(registry, PARENT, args));
                tokio::select! {
                    reached = notified(&launch.entered) => reached?,
                    _ = &mut pending => anyhow::bail!("response before host admission"),
                }
            }

            launch.release.notify_one();
            tokio::time::timeout(Duration::from_secs(3), async {
                let mut poll = tokio::time::interval(Duration::from_millis(5));
                loop {
                    poll.tick().await;
                    let row = pool.get().await?.query_one(
                        "SELECT r.status,
                                EXISTS(SELECT 1 FROM terminals WHERE agent_run_id = r.id AND state <> 'exited'),
                                EXISTS(SELECT 1 FROM task_dispatch_mutex WHERE run_id = r.id)
                         FROM agent_runs r WHERE r.task_id = $1::text::uuid AND r.machine_id = $2::text::uuid",
                        &[&TASK, &NODE],
                    ).await?;
                    let status: String = row.get(0);
                    let terminal_held: bool = row.get(1);
                    let lease_held: bool = row.get(2);
                    match (status.as_str(), io.node.load(Ordering::SeqCst)) {
                        ("pending", 1) => {
                            assert!(terminal_held && lease_held);
                            break;
                        }
                        ("cancelled" | "error", 0) => {
                            assert!(!terminal_held && !lease_held);
                            break;
                        }
                        _ => {}
                    }
                }
                Ok::<_, anyhow::Error>(())
            }).await??;
            Ok(())
        },
    )
}

#[test]
fn offline_node_and_depth_refusals_leave_rows_intact() -> Result<()> {
    fixture(
        FakeIo {
            node_offline: true,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let before = launch_rows(pool).await?;
            let mut args = spawn_arguments();
            args["machine"] = json!(NODE);
            let answer = call(registry, PARENT, args).await?;
            assert_eq!(answer["success"], false);
            assert_eq!(answer["error_code"], "node_offline");
            assert_eq!(launch_rows(pool).await?, before);

            pool.get()
                .await?
                .execute(
                    "UPDATE sessions SET agent_depth = 5 WHERE id = $1::text::uuid",
                    &[&CALLER],
                )
                .await?;
            pool.get()
                .await?
                .execute(
                    "UPDATE agent_definitions SET definition_json = jsonb_set(
                     definition_json, '{spawnable_agents}', '[\"synthetic-open-recipient\"]'::jsonb
                 ) WHERE name = 'synthetic-open-recipient'",
                    &[],
                )
                .await?;
            let mut args = spawn_arguments();
            args["parent_session_id"] = json!(CALLER);
            let answer = call(registry, PARENT, args).await?;
            assert_eq!(answer["success"], false);
            let error = answer["error"].as_str().expect("depth refusal");
            assert!(error.contains("depth") && error.contains('5'));
            assert_eq!(launch_rows(pool).await?, before);
            let mut shallow_parent = spawn_arguments();
            shallow_parent["parent_session_id"] = json!(PARENT);
            let answer = call(registry, CALLER, shallow_parent).await?;
            assert_eq!(answer["success"], false);
            let error = answer["error"]
                .as_str()
                .expect("depth refusal for the authenticated caller");
            assert!(error.contains("depth") && error.contains('5'));
            assert_eq!(launch_rows(pool).await?, before);
            assert_eq!(
                io.hub.load(Ordering::SeqCst) + io.node.load(Ordering::SeqCst),
                0
            );
            Ok(())
        },
    )
}

#[test]
fn missing_verified_caller_and_foreign_node_cannot_prepare_a_spawn() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let before = launch_rows(pool).await?;
        let mut unverified = context(PARENT);
        unverified.caller = None;
        let answer = registry
            .call("gobby-agents", "spawn_agent", unverified, spawn_arguments())
            .await;
        assert_authority_refusal(answer, &["caller", "identity", "auth"])?;
        assert_eq!(launch_rows(pool).await?, before);

        seed_foreign_machine_owner(pool).await?;
        let mut args = spawn_arguments();
        args["machine"] = json!(NODE);
        let answer = registry
            .call("gobby-agents", "spawn_agent", context(PARENT), args)
            .await;
        assert_authority_refusal(answer, &["machine", "node", "owner", "access"])?;
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(
            io.hub.load(Ordering::SeqCst) + io.node.load(Ordering::SeqCst),
            0
        );
        Ok(())
    })
}

#[test]
fn foreign_reporting_parent_is_refused_even_when_the_definition_allows_spawn() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        seed_foreign_machine_owner(pool).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET machine_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&NODE, &CALLER],
            )
            .await?;
        let before = launch_rows(pool).await?;
        let mut args = spawn_arguments();
        args["parent_session_id"] = json!(CALLER);
        let answer = registry
            .call("gobby-agents", "spawn_agent", context(PARENT), args.clone())
            .await;
        assert_authority_refusal(answer, &["parent", "owner", "access"])?;
        assert_eq!(launch_rows(pool).await?, before);

        let api_key = ToolCaller::ApiKey {
            user_id: USER.into(),
        };
        let mut key_context = context(PARENT);
        key_context.caller = Some(api_key.clone());
        let answer = registry
            .call("gobby-agents", "spawn_agent", key_context.clone(), args)
            .await;
        assert_authority_refusal(answer, &["parent", "owner", "access"])?;
        let mut foreign_context = context(CALLER);
        foreign_context.caller = Some(api_key);
        let answer = registry
            .call(
                "gobby-agents",
                "spawn_agent",
                foreign_context,
                spawn_arguments(),
            )
            .await;
        assert_authority_refusal(answer, &["session", "owner", "access"])?;
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(
            io.hub.load(Ordering::SeqCst) + io.node.load(Ordering::SeqCst),
            0
        );

        let answer = registry
            .call(
                "gobby-agents",
                "spawn_agent",
                key_context,
                spawn_arguments(),
            )
            .await?;
        assert_eq!(answer["success"], true);
        wait_for_status(pool, read_id(&answer, "run_id"), "running").await?;
        assert_eq!(io.hub.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

#[test]
fn a_same_owner_reporting_parent_is_distinct_from_the_verified_caller() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let mut args = spawn_arguments();
        args["parent_session_id"] = json!(CALLER);
        let before = launch_rows(pool).await?;
        set_reporting_parent_status(pool, "expired").await?;
        let answer = registry
            .call("gobby-agents", "spawn_agent", context(PARENT), args.clone())
            .await;
        assert_authority_refusal(answer, &["not live", "expired"])?;
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        assert_eq!(io.node.load(Ordering::SeqCst), 0);

        set_reporting_parent_status(pool, "active").await?;
        let answer = call(registry, PARENT, args).await?;
        assert_eq!(answer["success"], true);
        let run = read_id(&answer, "run_id");
        wait_for_status(pool, run, "running").await?;
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT parent_session_id, resume_metadata_json->>'caller_session_id'
             FROM agent_runs WHERE id = $1",
                &[&run],
            )
            .await?;
        assert_eq!(row.get::<_, Uuid>(0).to_string(), CALLER);
        assert_eq!(row.get::<_, String>(1), PARENT);
        assert_eq!(io.hub.load(Ordering::SeqCst), 1);
        assert!(!io.inserted_user_content_in_argv.load(Ordering::SeqCst));
        Ok(())
    })
}

async fn set_reporting_parent_status(pool: &Pool, status: &str) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET status = $1 WHERE id = $2::text::uuid",
            &[&status, &CALLER],
        )
        .await?;
    Ok(())
}

async fn seed_foreign_machine_owner(pool: &Pool) -> Result<()> {
    pool.get().await?.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
           VALUES ('{OTHER_USER}', 'unrelated@example.test', 'Synthetic foreign owner', 'synthetic');
         UPDATE machines SET owner_user_id = '{OTHER_USER}' WHERE id = '{NODE}';"
    )).await?;
    Ok(())
}

fn assert_authority_refusal(answer: Result<Value, ToolError>, words: &[&str]) -> Result<()> {
    let reason = match answer {
        Ok(answer) => {
            assert_eq!(answer["success"], false);
            answer["error"]
                .as_str()
                .expect("authority refusal")
                .to_owned()
        }
        Err(ToolError::Failed { code, message }) if code != "native_spawn_unavailable" => message,
        Err(error) => return Err(error.into()),
    };
    let reason = reason.to_lowercase();
    assert!(
        words.iter().any(|word| reason.contains(word)),
        "the refusal must identify the authority boundary"
    );
    Ok(())
}

#[test]
fn an_uncertain_health_probe_leaves_the_run_running() -> Result<()> {
    let health = Arc::new(Pause::default());
    fixture(
        FakeIo {
            uncertain_after_launch: true,
            health_pause: Some(Arc::clone(&health)),
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let answer = call(registry, PARENT, spawn_arguments()).await?;
            let run = read_id(&answer, "run_id");
            notified(&health.entered).await?;
            health.release.notify_one();
            notified(&health.returned).await?;
            assert_eq!(io.health_checks.load(Ordering::SeqCst), 2);
            let check =
                tokio::time::timeout(Duration::from_secs(1), wait_for_status(pool, run, "error"))
                    .await;
            assert!(
                check.is_err(),
                "an uncertain probe must leave the run unsettled"
            );
            assert_eq!(run_status(pool, run).await?, "running");
            Ok(())
        },
    )
}

#[test]
fn a_spawn_keeps_the_definition_timeout_and_prompt_only_seat_context() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, _| {
        pool.get()
            .await?
            .execute(
                "UPDATE agent_definitions SET definition_json = definition_json || $1
                 WHERE name = 'synthetic-open-recipient'",
                &[&json!({"timeout": 45, "execution_mode": "interactive", "idle_ttl_seconds": 180})],
            )
            .await?;
        let context = json!({"first_job": "Synthetic first job", "worktree": null});
        let mut args = spawn_arguments();
        args["seat_context"] = context.clone();
        let answer = call(registry, PARENT, args).await?;
        let run = read_id(&answer, "run_id");
        wait_for_status(pool, run, "running").await?;
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT r.timeout_seconds, v.variables -> 'seat_context',
                        r.resume_metadata_json ->> 'execution_mode',
                        r.resume_metadata_json -> 'idle_ttl_seconds'
                 FROM agent_runs r JOIN session_variables v ON v.session_id = r.child_session_id
                 WHERE r.id = $1",
                &[&run],
            )
            .await?;
        assert_eq!(row.get::<_, Option<f32>>(0), Some(45.0));
        assert_eq!(row.get::<_, Option<Value>>(1), Some(context));
        assert_eq!(row.get::<_, String>(2), "interactive");
        assert_eq!(row.get::<_, Value>(3), json!(180));
        Ok(())
    })
}

#[test]
fn an_explicit_zero_timeout_does_not_impose_a_run_timeout() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, _| {
        let mut args = spawn_arguments();
        args["timeout"] = json!(0);
        let answer = call(registry, PARENT, args).await?;
        let run = read_id(&answer, "run_id");
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT timeout_seconds FROM agent_runs WHERE id = $1",
                &[&run],
            )
            .await?;
        assert_eq!(row.get::<_, Option<f32>>(0), None);
        Ok(())
    })
}

#[test]
fn a_day_long_run_timeout_does_not_extend_the_host_launch_deadline() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let mut args = spawn_arguments();
        args["timeout"] = json!(86_400);
        let answer = call(registry, PARENT, args).await?;
        let run = read_id(&answer, "run_id");
        wait_for_status(pool, run, "running").await?;
        let budget = io.launch_budget.lock().unwrap().expect("launched once");
        assert!(budget > Duration::ZERO);
        assert!(budget <= Duration::from_secs(300));
        Ok(())
    })
}

#[test]
fn a_cancelled_run_after_launch_compensates_without_transferring_the_task() -> Result<()> {
    let launch = Arc::new(Pause::default());
    fixture(
        FakeIo {
            launch_pause: Some(Arc::clone(&launch)),
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            args["cleanup_isolation_on_failure"] = json!(true);
            let answer = call(registry, PARENT, args).await?;
            let run = read_id(&answer, "run_id");
            notified(&launch.entered).await?;
            let terminal: Uuid = pool
                .get()
                .await?
                .query_one(
                    "UPDATE agent_runs SET status = 'cancelled', completed_at = now()
                     WHERE id = $1 AND status = 'pending' RETURNING terminal_id",
                    &[&run],
                )
                .await?
                .get(0);
            launch.release.notify_one();
            notified(&launch.returned).await?;
            notified(&io.compensation_finished)
                .await
                .context("cancelled launch did not complete stop and revocation")?;

            assert_eq!(*io.stopped_terminal.lock().unwrap(), Some(terminal));
            assert_eq!(*io.compensated_run.lock().unwrap(), Some((run, true)));
            assert_eq!(io.cleanup_count.load(Ordering::SeqCst), 1);
            assert_eq!(run_status(pool, run).await?, "cancelled");
            assert_eq!(task_owner(pool).await?.to_string(), PARENT);
            assert_eq!(receipt_count(pool, run).await?, 0);
            Ok(())
        },
    )
}

#[test]
fn unconfirmed_stop_keeps_owned_isolation_available_for_recovery() -> Result<()> {
    let launch = Arc::new(Pause::default());
    fixture_with_binding(
        FakeIo {
            launch_pause: Some(Arc::clone(&launch)),
            stop_unconfirmed: true,
            ..FakeIo::default()
        },
        async |pool, registry, io, binding, _| {
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            args["cleanup_isolation_on_failure"] = json!(true);
            let answer = call(registry, PARENT, args).await?;
            let run = read_id(&answer, "run_id");
            notified(&launch.entered).await?;
            let terminal: Uuid = pool
                .get()
                .await?
                .query_one(
                    "UPDATE agent_runs SET status = 'cancelled', completed_at = now()
                     WHERE id = $1 AND status = 'pending' RETURNING terminal_id",
                    &[&run],
                )
                .await?
                .get(0);
            launch.release.notify_one();
            tokio::time::timeout(Duration::from_secs(3), async {
                let mut poll = tokio::time::interval(Duration::from_millis(5));
                loop {
                    poll.tick().await;
                    let phase: Option<String> = pool
                        .get()
                        .await?
                        .query_one(
                            "SELECT resume_metadata_json->>'native_spawn_phase'
                             FROM agent_runs WHERE id = $1",
                            &[&run],
                        )
                        .await?
                        .get(0);
                    if phase.as_deref() == Some("stop_retry") {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await
            .context("unconfirmed stop did not settle into the durable retry phase")??;
            assert_eq!(*io.stopped_terminal.lock().unwrap(), Some(terminal));
            assert_eq!(io.cleanup_count.load(Ordering::SeqCst), 0);
            assert!(io.compensated_run.lock().unwrap().is_none());
            assert_eq!(task_owner(pool).await?.to_string(), PARENT);
            assert_eq!(receipt_count(pool, run).await?, 0);

            binding.send_replace(None);
            pool.revoke_fence();
            store_epoch(pool, 2).await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
            let successor = Arc::new(FakeIo::default());
            binding.send_replace(Some(test_host(pool, &successor)?));
            let _ = call(registry, PARENT, spawn_arguments()).await?;
            notified(&successor.compensation_finished)
                .await
                .context("the successor did not confirm the stop and remove the isolation")?;
            assert_eq!(*successor.stopped_terminal.lock().unwrap(), Some(terminal));
            assert_eq!(
                *successor.compensated_run.lock().unwrap(),
                Some((run, true))
            );
            assert_eq!(successor.cleanup_count.load(Ordering::SeqCst), 1);
            let _ = call(registry, PARENT, spawn_arguments()).await?;
            assert_eq!(successor.cleanup_count.load(Ordering::SeqCst), 1);
            Ok(())
        },
    )
}

#[test]
fn a_claim_and_a_spawn_start_use_the_same_task_first_lock_order() -> Result<()> {
    use gobby_core::session_variables::SessionVariableTransfer;

    let launch = Arc::new(Pause::default());
    fixture(
        FakeIo {
            launch_pause: Some(Arc::clone(&launch)),
            ..FakeIo::default()
        },
        async |pool, registry, _| {
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            let answer = call(registry, PARENT, args).await?;
            let run = read_id(&answer, "run_id");
            notified(&launch.entered).await?;
            let observer = pool.get().await?;
            pool.transaction(None, async |tx| {
                let pid: i32 = tx
                    .query_one(
                        "SELECT pg_backend_pid() FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
                        &[&TASK],
                    )
                    .await?
                    .try_get(0)?;
                launch.release.notify_one();
                tokio::time::timeout(Duration::from_secs(3), async {
                    let mut poll = tokio::time::interval(Duration::from_millis(5));
                    loop {
                        poll.tick().await;
                        let blocked = observer
                            .query_one(
                                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                 WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                                &[&pid],
                            )
                            .await?
                            .get::<_, bool>(0);
                        if blocked {
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                })
                .await??;
                let variables = SessionVariableTransfer::new([Uuid::parse_str(PARENT)?]);
                tx.execute("SET LOCAL lock_timeout = '250ms'", &[]).await?;
                tx.acquire_lock(&variables).await?;
                Ok::<_, anyhow::Error>(())
            })
            .await?;
            drop(observer);
            wait_for_status(pool, run, "running").await?;
            assert_eq!(
                task_owner(pool).await?,
                read_id(&answer, "child_session_id")
            );
            assert_eq!(receipt_count(pool, run).await?, 1);
            Ok(())
        },
    )
}

#[test]
fn same_lease_cancelled_prepare_retires_after_preparation_finishes() -> Result<()> {
    assert_eq!(cancelled_prepare_retires(false)?, 0);
    Ok(())
}

#[test]
fn successful_preparation_after_same_lease_cancel_retires_without_dispatch() -> Result<()> {
    assert_eq!(cancelled_prepare_retires(true)?, 0);
    Ok(())
}

fn cancelled_prepare_retires(succeeds: bool) -> Result<usize> {
    let prepare = Arc::new(Pause::default());
    fixture_with_binding(FakeIo::default(), async |pool, registry, _, binding, _| {
        let io = Arc::new(FakeIo::default());
        let host = SpawnHost::new(
            Arc::clone(pool),
            MACHINE.parse()?,
            Arc::new(PausedPreparation {
                effects: Arc::clone(&io),
                pause: Arc::clone(&prepare),
                succeeds,
            }),
            Duration::from_millis(10),
        )?;
        binding.send_replace(Some(Arc::new(host)));
        let mut args = spawn_arguments();
        args["cleanup_isolation_on_failure"] = json!(true);
        let run = read_id(&call(registry, PARENT, args).await?, "run_id");
        notified(&prepare.entered).await?;
        end_prepared_run(pool, run).await?;
        let mut control = spawn_arguments();
        control["machine"] = json!(NODE);
        let answer = call(registry, PARENT, control).await?;
        assert_eq!(answer["status"], "pending");
        assert_eq!(native_phase(pool, run).await?.as_deref(), Some("prepare"));
        assert!(io.compensated_run.lock().unwrap().is_none());
        assert!(io.stopped_terminal.lock().unwrap().is_none());
        prepare.release.notify_one();
        notified(&prepare.returned).await?;
        notified(&io.compensation_finished)
            .await
            .context("same lease did not retire the cancelled preparation")?;
        assert_eq!(*io.compensated_run.lock().unwrap(), Some((run, true)));
        assert!(io.stopped_terminal.lock().unwrap().is_none());
        assert_eq!(io.node.load(Ordering::SeqCst), 1);
        Ok(io.hub.load(Ordering::SeqCst))
    })
}

#[test]
fn same_lease_cancelled_in_doubt_launch_stops_then_retires() -> Result<()> {
    fixture(
        FakeIo {
            lost_hub_replies: 1,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let mut args = spawn_arguments();
            args["cleanup_isolation_on_failure"] = json!(true);
            let run = read_id(&call(registry, PARENT, args).await?, "run_id");
            wait_for_phase(pool, run, "uncertain").await?;
            let terminal = end_prepared_run(pool, run).await?;
            let _ = call(registry, PARENT, spawn_arguments()).await?;
            notified(&io.compensation_finished)
                .await
                .context("same lease did not finish retirement after an in-doubt launch")?;
            assert_eq!(*io.stopped_terminal.lock().unwrap(), Some(terminal));
            assert_eq!(
                *io.stop_seen_at_compensation.lock().unwrap(),
                Some(terminal)
            );
            assert_eq!(*io.compensated_run.lock().unwrap(), Some((run, true)));
            assert_eq!(io.cleanup_count.load(Ordering::SeqCst), 1);
            assert_eq!(receipt_count(pool, run).await?, 0);
            Ok(())
        },
    )
}

#[test]
fn same_lease_unconfirmed_stop_keeps_isolation_until_the_next_confirmed_stop() -> Result<()> {
    fixture(
        FakeIo {
            lost_hub_replies: 1,
            refuse_next_stop: AtomicBool::new(true),
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let mut args = spawn_arguments();
            args["cleanup_isolation_on_failure"] = json!(true);
            let run = read_id(&call(registry, PARENT, args).await?, "run_id");
            wait_for_phase(pool, run, "uncertain").await?;
            let terminal = end_prepared_run(pool, run).await?;
            let _ = call(registry, PARENT, spawn_arguments()).await?;
            wait_for_phase(pool, run, "stop_retry").await?;
            assert_eq!(*io.stopped_terminal.lock().unwrap(), Some(terminal));
            assert!(io.compensated_run.lock().unwrap().is_none());
            assert_eq!(io.cleanup_count.load(Ordering::SeqCst), 0);
            let _ = call(registry, PARENT, spawn_arguments()).await?;
            notified(&io.compensation_finished).await?;
            assert_eq!(
                *io.stop_seen_at_compensation.lock().unwrap(),
                Some(terminal)
            );
            assert_eq!(io.cleanup_count.load(Ordering::SeqCst), 1);
            Ok(())
        },
    )
}

#[test]
fn recovered_live_spawn_transfers_the_requested_claim() -> Result<()> {
    assert!(recovered_live_spawn_claim(true, false)?);
    Ok(())
}

#[test]
fn recovery_stops_a_live_process_when_its_terminal_cannot_be_finalized() -> Result<()> {
    fixture(
        FakeIo {
            lost_hub_replies: 1,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let mut args = spawn_arguments();
            args["cleanup_isolation_on_failure"] = json!(true);
            let run = read_id(&call(registry, PARENT, args).await?, "run_id");
            wait_for_phase(pool, run, "uncertain").await?;
            let terminal: Uuid = pool
                .get()
                .await?
                .query_one("SELECT terminal_id FROM agent_runs WHERE id = $1", &[&run])
                .await?
                .get(0);
            let mut control = spawn_arguments();
            control["machine"] = json!(NODE);
            assert_eq!(call(registry, PARENT, control).await?["status"], "pending");
            notified(&io.compensation_finished).await?;
            assert_eq!(run_status(pool, run).await?, "error");
            assert_eq!(
                *io.stop_seen_at_compensation.lock().unwrap(),
                Some(terminal)
            );
            assert_eq!(receipt_count(pool, run).await?, 0);
            Ok(())
        },
    )
}

#[test]
fn recovery_cannot_finalize_when_the_run_points_to_another_terminal() -> Result<()> {
    assert_eq!(recovery_refuses_stale_terminal_observation(false)?, None);
    Ok(())
}

#[test]
fn recovery_cannot_fail_a_run_from_its_previous_dead_terminal() -> Result<()> {
    assert_eq!(recovery_refuses_stale_terminal_observation(true)?, None);
    Ok(())
}

fn recovery_refuses_stale_terminal_observation(dead: bool) -> Result<Option<Uuid>> {
    let health = Arc::new(Pause::default());
    fixture(
        FakeIo {
            lost_hub_replies: 1,
            health_checks: AtomicUsize::new(1),
            health_pause: Some(Arc::clone(&health)),
            dead_after_launch: dead,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let answer = call(registry, PARENT, spawn_arguments()).await?;
            let run = read_id(&answer, "run_id");
            wait_for_phase(pool, run, "uncertain").await?;
            let old: Uuid = pool
                .get()
                .await?
                .query_one(
                    "UPDATE terminals SET state = 'live', host_epoch = 'fixture-epoch',
                        locator = jsonb_build_object('host_terminal_id', id),
                        locator_key = 'native:fixture-epoch:' || id::text
                 WHERE agent_run_id = $1 RETURNING id",
                    &[&run],
                )
                .await?
                .get(0);
            let replacement = Uuid::new_v4();
            let mut control = spawn_arguments();
            control["machine"] = json!(NODE);
            let (answer, moved) = tokio::join!(call(registry, PARENT, control), async {
                let moved = async {
                    notified(&health.entered).await?;
                    let client = pool.get().await?;
                    let already_probed: bool = client.query_one(
                        "SELECT resume_metadata_json ? 'native_spawn_last_probe' FROM agent_runs WHERE id = $1",
                        &[&run],
                    ).await?.get(0);
                    assert!(!already_probed, "the run must still have its first probe in flight");
                    client.execute(
                        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
                         SELECT $1, backend, ownership, 'pending', 'replacement-fixture', machine_id, project_id
                         FROM terminals WHERE id = $2",
                        &[&replacement, &old],
                    ).await?;
                    client.execute(
                        "UPDATE agent_runs SET terminal_id = $2 WHERE id = $1",
                        &[&run, &replacement],
                    ).await?;
                    Ok::<_, anyhow::Error>(())
                }.await;
                health.release.notify_one();
                moved
            });
            moved?;
            assert_eq!(answer?["status"], "pending");
            let status = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let row = pool
                        .get()
                        .await?
                        .query_one(
                            "SELECT status, resume_metadata_json ? 'native_spawn_last_probe'
                         FROM agent_runs WHERE id = $1",
                            &[&run],
                        )
                        .await?;
                    let status: String = row.get(0);
                    if status != "pending" || row.get::<_, bool>(1) {
                        break Ok::<_, anyhow::Error>(status);
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await??;
            assert_eq!(status, "pending");
            assert_eq!(receipt_count(pool, run).await?, 0);
            assert!(io.compensated_run.lock().unwrap().is_none());
            Ok(*io.stopped_terminal.lock().unwrap())
        },
    )
}

#[test]
fn a_stalled_recovery_probe_does_not_hold_an_unrelated_spawn_response() -> Result<()> {
    let health = Arc::new(Pause::default());
    fixture(
        FakeIo {
            lost_hub_replies: 1,
            health_checks: AtomicUsize::new(1),
            health_pause: Some(Arc::clone(&health)),
            ..FakeIo::default()
        },
        async |pool, registry, _| {
            let answer = call(registry, PARENT, spawn_arguments()).await?;
            wait_for_phase(pool, read_id(&answer, "run_id"), "uncertain").await?;
            let mut control = spawn_arguments();
            control["machine"] = json!(NODE);
            let (returned, observed) = tokio::sync::oneshot::channel();
            let (answer, before_release) = tokio::join!(
                async {
                    let answer = call(registry, PARENT, control).await;
                    let _ = returned.send(());
                    answer
                },
                async {
                    notified(&health.entered).await?;
                    let result = tokio::time::timeout(Duration::from_secs(2), observed).await;
                    health.release.notify_one();
                    Ok::<_, anyhow::Error>(result)
                }
            );
            assert_eq!(answer?["status"], "pending");
            before_release?.context("unrelated spawn waited for the recovery probe")??;
            Ok(())
        },
    )
}

#[test]
fn recovered_live_spawn_does_not_transfer_an_unrequested_claim() -> Result<()> {
    assert!(!recovered_live_spawn_claim(false, false)?);
    Ok(())
}

#[test]
fn recovered_live_spawn_keeps_the_claim_of_a_third_session() -> Result<()> {
    assert!(recovered_live_spawn_claim(true, true)?);
    Ok(())
}

fn recovered_live_spawn_claim(claim: bool, moved_claim: bool) -> Result<bool> {
    fixture(
        FakeIo {
            lost_hub_replies: 1,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            args["claim"] = json!(claim);
            let answer = call(registry, PARENT, args).await?;
            let run = read_id(&answer, "run_id");
            let child = read_id(&answer, "child_session_id");
            wait_for_phase(pool, run, "uncertain").await?;
            if moved_claim {
                pool.get()
                    .await?
                    .execute(
                        "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                        &[&TASK, &CALLER],
                    )
                    .await?;
            } else if !claim {
                pool.get()
                    .await?
                    .execute(
                        "UPDATE agent_runs SET task_id = $2::text::uuid WHERE id = $1",
                        &[&run, &TASK],
                    )
                    .await?;
            }
            pool.get()
                .await?
                .execute(
                    "UPDATE terminals SET state = 'live', host_epoch = 'fixture-epoch',
                            locator = jsonb_build_object('host_terminal_id', id),
                            locator_key = 'native:fixture-epoch:' || id::text
                     WHERE agent_run_id = $1",
                    &[&run],
                )
                .await?;
            let _ = call(registry, PARENT, spawn_arguments()).await?;
            wait_for_status(pool, run, "running")
                .await
                .context("live exact terminal was not finalized")?;
            let expected_owner = if moved_claim {
                CALLER.parse()?
            } else if claim {
                child
            } else {
                PARENT.parse()?
            };
            assert_eq!(task_owner(pool).await?, expected_owner);
            if moved_claim {
                let claimed: Option<Uuid> = pool
                    .get()
                    .await?
                    .query_one(
                        "SELECT claimed_session_id FROM agent_runs WHERE id = $1",
                        &[&run],
                    )
                    .await?
                    .get(0);
                assert!(claimed.is_none());
            }
            assert_eq!(receipt_count(pool, run).await?, 1);
            let receipt_claim: bool = pool
                .get()
                .await?
                .query_one(
                    "SELECT (metadata_json->>'claim')::bool FROM inter_session_messages
                     WHERE message_type = 'agent_started' AND metadata_json->>'run_id' = $1",
                    &[&run.to_string()],
                )
                .await?
                .get(0);
            assert!(io.stopped_terminal.lock().unwrap().is_none());
            Ok(receipt_claim)
        },
    )
}

#[test]
fn unresolved_launches_do_not_starve_the_ninth_attempt() -> Result<()> {
    fixture(
        FakeIo {
            lost_hub_replies: 9,
            scan_health: true,
            ..FakeIo::default()
        },
        async |pool, registry, io| {
            pool.get()
                .await?
                .execute(
                    "INSERT INTO config_store (key, value) VALUES ('max_active_agents', '20')
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                    &[],
                )
                .await?;
            let mut attempts = Vec::new();
            for _ in 0..9 {
                let answer = call(registry, PARENT, spawn_arguments()).await?;
                assert_eq!(answer["success"], true);
                let run = read_id(&answer, "run_id");
                wait_for_phase(pool, run, "uncertain").await?;
                attempts.push(run);
            }
            let target = attempts.pop().unwrap();
            *io.dead_scan_run.lock().unwrap() = Some(target);
            for _ in 0..3 {
                let _ = call(registry, PARENT, spawn_arguments()).await?;
            }
            wait_for_status(pool, target, "cancelled")
                .await
                .context("uncertain older launches starved the ninth attempt")?;
            for run in attempts {
                assert_eq!(run_status(pool, run).await?, "pending");
            }
            Ok(())
        },
    )
}

async fn end_prepared_run(pool: &Pool, run: Uuid) -> Result<Uuid> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "UPDATE agent_runs SET status = 'cancelled', completed_at = now()
             WHERE id = $1 AND status = 'pending' RETURNING terminal_id",
            &[&run],
        )
        .await?
        .get(0))
}

async fn native_phase(pool: &Pool, run: Uuid) -> Result<Option<String>> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT resume_metadata_json->>'native_spawn_phase' FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await?
        .get(0))
}

pub(super) async fn wait_for_phase(pool: &Pool, run: Uuid, phase: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if native_phase(pool, run).await?.as_deref() == Some(phase) {
                break Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("spawn attempt did not enter the expected phase")?
}

async fn run_status(pool: &Pool, run: Uuid) -> Result<String> {
    Ok(pool
        .get()
        .await?
        .query_one("SELECT status FROM agent_runs WHERE id = $1", &[&run])
        .await?
        .get(0))
}

async fn task_owner(pool: &Pool) -> Result<Uuid> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT claimed_by_session_id FROM tasks WHERE id = $1::text::uuid",
            &[&TASK],
        )
        .await?
        .get(0))
}

async fn receipt_count(pool: &Pool, run: Uuid) -> Result<i64> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM inter_session_messages
         WHERE message_type = 'agent_started' AND metadata_json->>'run_id' = $1",
            &[&run.to_string()],
        )
        .await?
        .get(0))
}

pub(super) type TestSpawnBinding = watch::Sender<Option<Arc<SpawnHost>>>;
