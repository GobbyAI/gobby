use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::periodic::{NativeStep, NativeStop};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeContext};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use tokio::sync::watch;
use uuid::Uuid;

use crate::fixture_database;

const MACHINE: Uuid = Uuid::from_u128(201);
const FOREIGN_MACHINE: Uuid = Uuid::from_u128(202);
const PARENT: Uuid = Uuid::from_u128(301);
const RUNNING: Uuid = Uuid::from_u128(401);
const PENDING: Uuid = Uuid::from_u128(402);
const RECENT_RUNNING: Uuid = Uuid::from_u128(403);
const RECENT_PENDING: Uuid = Uuid::from_u128(404);
const FOREIGN: Uuid = Uuid::from_u128(405);
const DEPLOYMENT: &str = "stale-sweep-fixture";

struct Deliveries {
    home: PathBuf,
    reject_once: Mutex<Option<Uuid>>,
    accepted: Mutex<Vec<Uuid>>,
}

impl CompletionDelivery for Deliveries {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        let CompletionHandoff::Existing { run_id, .. } = handoff else {
            panic!("expected a committed run handoff");
        };
        let mut reject = self.reject_once.lock().unwrap();
        if *reject == Some(run_id) {
            *reject = None;
            return Box::pin(async { Err(CompletionRefusal::AdmissionClosed) });
        }
        assert!(
            root(&self.home, run_id).is_dir(),
            "run {run_id} lost its root before handoff acceptance"
        );
        self.accepted.lock().unwrap().push(run_id);
        Box::pin(async { Ok(()) })
    }
}

fn constructor(
    home: &Path,
    database_url: &str,
    pool: Arc<Pool>,
    fence: &WriteFence,
    deliveries: Arc<Deliveries>,
) -> Result<Arc<dyn NativeStep>> {
    let entry = NATIVE_STEPS
        .iter()
        .find(|entry| entry.group == "agent-monitor" && entry.step == "acknowledged-stale-sweep")
        .context("the production registry must declare the acknowledged-stale sweep")?;
    let mut extensions = Extensions::new();
    extensions.insert::<Arc<dyn CompletionDelivery>>(deliveries);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    Ok((entry.construct)(&NativeContext {
        database_url,
        home,
        fence: Some(fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    })?)
}

fn root(home: &Path, run: Uuid) -> std::path::PathBuf {
    home.join("run").join("sandbox").join(run.to_string())
}

fn fixture<T>(
    check: impl AsyncFnOnce(
        &Arc<Pool>,
        Arc<dyn NativeStep>,
        &Arc<Deliveries>,
        &Path,
        &WriteFence,
    ) -> Result<T>,
) -> Result<T> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let database = fixture_database::migrated_database(&guard)?;
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
           ('50000000-0000-0000-0000-000000000001', 'sweep@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
           ('{MACHINE}', 'stale-sweep', '50000000-0000-0000-0000-000000000001'),
           ('{FOREIGN_MACHINE}', 'other-sweep', '50000000-0000-0000-0000-000000000001');
         INSERT INTO projects (id, name) VALUES ('00000000-0000-0000-0000-000000000065', 'stale-sweep');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
           VALUES ('{PARENT}', 'parent', '{MACHINE}', 'codex', '00000000-0000-0000-0000-000000000065', 1, 'active');
         INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
           VALUES ('{DEPLOYMENT}', 1, 'synthetic');"
    ))?;
    for (run, machine, status, minutes) in [
        (RUNNING, MACHINE, "running", 35_i32),
        (PENDING, MACHINE, "pending", 65),
        (RECENT_RUNNING, MACHINE, "running", 25),
        (RECENT_PENDING, MACHINE, "pending", 55),
        (FOREIGN, FOREIGN_MACHINE, "running", 65),
    ] {
        admin.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status,
                started_at, created_at, updated_at)
             VALUES ($1, $2, $3, 'fixture', '', $4,
                now() - $5::int * interval '1 minute', now() - $5::int * interval '1 minute',
                now() - $5::int * interval '1 minute')",
            &[&run, &machine, &PARENT, &status, &minutes],
        )?;
        std::fs::create_dir_all(root(home.path(), run))?;
    }
    let fence = WriteFence::new(DEPLOYMENT, 1);
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-stale-sweep-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(fence.clone()),
    );
    let deliveries = Arc::new(Deliveries {
        home: home.path().to_path_buf(),
        reject_once: Mutex::new(None),
        accepted: Mutex::new(Vec::new()),
    });
    let step = constructor(
        home.path(),
        database.url(),
        Arc::clone(&pool),
        &fence,
        Arc::clone(&deliveries),
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(check(&pool, step, &deliveries, home.path(), &fence))
}

async fn status(pool: &Pool, run: Uuid) -> Result<String> {
    Ok(pool
        .get()
        .await?
        .query_one("SELECT status FROM agent_runs WHERE id = $1", &[&run])
        .await?
        .get(0))
}

#[test]
fn due_stale_sweep_settles_local_runs_and_hands_off_each_completion_once() -> Result<()> {
    fixture(async |pool, step, deliveries, home, _| {
        *deliveries.reject_once.lock().unwrap() = Some(PENDING);
        let (_stop, stop) = watch::channel(false);
        for _ in 0..10 {
            let result = step.run(NativeStop(stop.clone())).await;
            assert!(result.ok, "{result:?}");
        }
        assert_eq!(status(pool, RUNNING).await?, "running");
        assert_eq!(status(pool, PENDING).await?, "pending");
        assert!(deliveries.accepted.lock().unwrap().is_empty());

        let _ = step.run(NativeStop(stop.clone())).await;
        assert_eq!(status(pool, RUNNING).await?, "timeout");
        assert_eq!(status(pool, PENDING).await?, "error");
        assert_eq!(status(pool, RECENT_RUNNING).await?, "running");
        assert_eq!(status(pool, RECENT_PENDING).await?, "pending");
        assert_eq!(status(pool, FOREIGN).await?, "running");
        assert_eq!(*deliveries.accepted.lock().unwrap(), [RUNNING]);
        assert!(deliveries.reject_once.lock().unwrap().is_none());
        assert!(
            !root(home, RUNNING).exists(),
            "accepted run root survives reaping"
        );
        assert!(
            root(home, PENDING).is_dir(),
            "refused handoff lost its run root"
        );
        for kept in [RECENT_RUNNING, RECENT_PENDING, FOREIGN] {
            assert!(
                root(home, kept).is_dir(),
                "an ineligible run root was removed"
            );
        }
        for _ in 0..10 {
            let replay = step.run(NativeStop(stop.clone())).await;
            assert!(replay.ok, "{replay:?}");
        }
        assert_eq!(*deliveries.accepted.lock().unwrap(), [RUNNING, PENDING]);
        assert_eq!(status(pool, PENDING).await?, "error");
        assert!(
            !root(home, PENDING).exists(),
            "accepted retry did not reap its root"
        );
        for _ in 0..10 {
            let replay = step.run(NativeStop(stop.clone())).await;
            assert!(replay.ok, "{replay:?}");
        }
        assert_eq!(*deliveries.accepted.lock().unwrap(), [RUNNING, PENDING]);
        Ok(())
    })
}

#[test]
fn due_stale_sweep_cannot_settle_runs_after_lease_replacement() -> Result<()> {
    fixture(async |pool, step, deliveries, home, _| {
        let (_stop, stop) = watch::channel(false);
        for _ in 0..10 {
            let result = step.run(NativeStop(stop.clone())).await;
            assert!(result.ok, "{result:?}");
        }
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        let result = step.run(NativeStop(stop)).await;
        assert!(!result.ok);
        assert_eq!(status(pool, RUNNING).await?, "running");
        assert_eq!(status(pool, PENDING).await?, "pending");
        assert!(deliveries.accepted.lock().unwrap().is_empty());
        assert!(root(home, RUNNING).is_dir());
        assert!(root(home, PENDING).is_dir());
        Ok(())
    })
}

#[test]
fn mutation_corpus_cleanup_executes_the_acknowledged_sweep() -> Result<()> {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use gobby_agents::family::AgentsFamily;
    use gobby_core::admission::{Admission, Caller};
    use gobby_core::postgres_pool::TransactionError;
    use gobby_core::route_family::RouteFamily;
    use gobby_daemon::lifecycle::stop::control::StopControl;
    use serde_json::{Value, json};

    fixture(async |pool, _, deliveries, home, fence| {
        let (stop, _requests) = StopControl::new();
        let mut extensions = Extensions::new();
        extensions.insert::<Arc<dyn CompletionDelivery>>(deliveries.clone());
        gobby_daemon::agent_mutation_http::install(&mut extensions, fence.clone(), stop);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(pool)),
            config,
            home: home.to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let family = AgentsFamily::new();
        <AgentsFamily as RouteFamily<()>>::start(&family, &context)
            .await
            .map_err(|error| anyhow::anyhow!("start agent family for sweep fixture: {error:?}"))?;
        let recording: Value = serde_json::from_str(include_str!(
            "../../../tests/contracts/v3/agents_http_cleanup_nothing_stale.json"
        ))?;
        let call = async || -> Result<(u16, Value)> {
            let mut request = Request::post("/api/agents/cleanup")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(
                    &recording["request"]["body"],
                )?))?;
            request
                .extensions_mut()
                .insert(Admission::Admitted(Caller::BreakGlass));
            let response = <AgentsFamily as RouteFamily<()>>::serve_claim(
                &family,
                &(),
                ([127, 0, 0, 1], 4100).into(),
                request,
            )
            .await
            .expect_err("the native cleanup route answers");
            let status = response.status().as_u16();
            let body = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
            Ok((status, body))
        };
        pool.fenced_transaction(None, async |txn| {
            txn.execute(
                "UPDATE agent_runs SET started_at = now(), created_at = now(), updated_at = now()
                 WHERE machine_id = $1",
                &[&MACHINE],
            )
            .await?;
            Ok::<_, TransactionError>(())
        })
        .await?;
        let (status_code, body) = call().await?;
        assert_eq!(json!(status_code), recording["response"]["status"]);
        assert_eq!(body, recording["response"]["body"]);
        assert!(deliveries.accepted.lock().unwrap().is_empty());

        pool.fenced_transaction(None, async |txn| {
            txn.execute(
                "UPDATE agent_runs SET started_at = now() - interval '65 minutes',
                     created_at = now() - interval '65 minutes', updated_at = now() - interval '65 minutes'
                 WHERE id = ANY($1)",
                &[&vec![RUNNING, PENDING]],
            ).await?;
            Ok::<_, TransactionError>(())
        }).await?;
        let mut oversized = Request::post("/api/agents/cleanup")
            .header("content-type", "application/json")
            .body(Body::from(vec![b' '; 2 * 1024 * 1024 + 1]))?;
        oversized
            .extensions_mut()
            .insert(Admission::Admitted(Caller::BreakGlass));
        let response = <AgentsFamily as RouteFamily<()>>::serve_claim(
            &family,
            &(),
            ([127, 0, 0, 1], 4100).into(),
            oversized,
        )
        .await
        .expect_err("the native cleanup route refuses oversized requests");
        assert_eq!(response.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(status(pool, RUNNING).await?, "running");
        assert_eq!(status(pool, PENDING).await?, "pending");
        assert!(deliveries.accepted.lock().unwrap().is_empty());

        assert_eq!(call().await?, (200, json!({"run_ids": [RUNNING, PENDING]})));
        assert_eq!(status(pool, RUNNING).await?, "timeout");
        assert_eq!(status(pool, PENDING).await?, "error");
        assert_eq!(*deliveries.accepted.lock().unwrap(), [RUNNING, PENDING]);
        assert_eq!(status(pool, FOREIGN).await?, "running");
        Ok(())
    })
}
