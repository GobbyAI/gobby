//! The coordination wait cut: one delivery worker per generation, owned by the door.

use std::cell::OnceCell;
use std::path::Path;

use anyhow::{Context, Result};
use gobby_agents::coordination_wait::{CoordinationWaits, WaitCondition, WaitRequest};
use gobby_agents::messaging::{Message, WakeOutcome};
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::WriteFence;
use serde_json::Value;
use uuid::Uuid;

use super::*;
use crate::agent_tools::coordination_wait::WaitsOwner;
use crate::hook_handlers::test_support::with_hook_database_on_prepared;
use crate::lifecycle::backend::{BackendConfig, BackendSupervisor};
use crate::lifecycle::ownership::OWNER_TABLE;
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::service_inventory::SERVICE_START_ORDER;
use crate::lifecycle::services::StartEntry;
use crate::lifecycle::worker_handshake::RunnerMode;

const WAITER: Uuid = Uuid::from_u128(1);
const OWNER: Uuid = Uuid::from_u128(2);
const USER: Uuid = Uuid::from_u128(3);
const MACHINE: Uuid = Uuid::from_u128(4);
const PROJECT: Uuid = Uuid::from_u128(5);
const TOKEN: &str = "fixture-waits-lease";
const LIMIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Wakes(Mutex<Vec<Uuid>>);

impl WakeDispatcher for Wakes {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("wakes")
                .extend(messages.iter().map(|message| message.id));
            Ok(messages
                .iter()
                .map(|message| WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered: true,
                    details: Value::Null,
                })
                .collect())
        })
    }
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-waits-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

/// Never connects.
fn lazy_pool() -> Result<Arc<Pool>> {
    pool("postgresql://test@127.0.0.1:1/test")
}

fn fixture(test: impl AsyncFnOnce(Arc<Pool>) -> Result<()>) -> Result<()> {
    let url = OnceCell::new();
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |database| {
            url.set(database.to_owned()).expect("one database");
            Ok(())
        },
        async |_| {
            let pool = pool(url.get().context("fixture database")?)?;
            pool.get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO users (id, email, name, password_hash)
                       VALUES ('{USER}', 'waits@example.test', 'Fixture', 'fixture');
                     INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{USER}');
                     INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'waits-fixture');
                     INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                       VALUES ('{OWNER}', 'owner', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                              ('{WAITER}', 'waiter', '{MACHINE}', 'codex', '{PROJECT}', 'active');
                     INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                       VALUES ('{TOKEN}', 1, 'fixture');"
                ))
                .await?;
            pool.rebind_fence(WriteFence::new(TOKEN, 1));
            test(pool).await
        },
    )
}

fn parts(home: &Path, pool: Option<Arc<Pool>>, wakes: Option<&Arc<Wakes>>) -> ContextParts {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::default();
    if let Some(wakes) = wakes {
        let wakes: Arc<dyn WakeDispatcher> = wakes.clone();
        extensions.insert(wakes);
    }
    ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: pool,
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }
}

fn empty_door() -> ServedDoor {
    ServedDoor {
        door: None,
        drain: None,
        processor: None,
        handoff_owner: None,
        replay: None,
        holds: None,
        waits: None,
        dropped: false,
    }
}

/// A wait of the waiter that its owner has already released.
async fn released_wait(pool: &Pool, key: &str) -> Result<String> {
    let id = CoordinationWaits(pool)
        .register(WaitRequest {
            waiter: WAITER,
            owner: OWNER,
            condition: WaitCondition::Key(key),
            timeout_seconds: 900.0,
        })
        .await?
        .id;
    let metadata = serde_json::json!({"coordination_key": key}).to_string();
    pool.get()
        .await?
        .execute(
            "INSERT INTO inter_session_messages
                (id, from_session, to_session, content, priority, message_type, metadata_json, sent_at)
             VALUES ($1, $2, $3, 'released', 'normal', 'coordination_release', $4::text::jsonb,
                     clock_timestamp())",
            &[&Uuid::new_v4(), &OWNER, &WAITER, &metadata],
        )
        .await?;
    Ok(id)
}

/// Whether the wait is delivered, and how many notices it has.
async fn stored(pool: &Pool, id: &str) -> Result<(bool, i64)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT delivered_at IS NOT NULL,
                (SELECT count(*) FROM inter_session_messages
                 WHERE message_type = 'completion_notification'
                   AND metadata_json->>'completion_id' = w.id)
             FROM coordination_waits w WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

async fn wait_for_delivery(pool: &Pool, id: &str) -> Result<()> {
    tokio::time::timeout(LIMIT, async {
        while !stored(pool, id).await?.0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok(())
    })
    .await?
}

fn owns_waits(parts: &ContextParts) -> bool {
    matches!(
        parts.extensions.get::<WaitsOwner>().as_deref(),
        Some(WaitsOwner::Native)
    )
}

#[test]
fn a_cut_door_delivers_each_wait_once_and_stops_with_the_door() -> Result<()> {
    fixture(async |pool| {
        let home = tempfile::tempdir()?;
        let wakes = Arc::new(Wakes::default());
        let mut parts = parts(home.path(), Some(Arc::clone(&pool)), Some(&wakes));
        let idle = Arc::strong_count(&wakes);
        let first = released_wait(&pool, "first").await?;

        let mut served = empty_door();
        publish_waits(&mut served, &mut parts, MACHINE, true);
        assert!(owns_waits(&parts), "a started worker owns the waits");
        wait_for_delivery(&pool, &first).await?;
        shutdown(Some(served)).await;

        assert_eq!(
            Arc::strong_count(&wakes),
            idle,
            "the stopped worker has let go of the dispatcher"
        );
        let second = released_wait(&pool, "second").await?;
        assert_eq!(stored(&pool, &first).await?, (true, 1));
        assert_eq!(stored(&pool, &second).await?, (false, 0));
        assert_eq!(wakes.0.lock().expect("wakes").len(), 1);
        Ok(())
    })
}

#[test]
fn a_door_dropped_before_shutdown_stops_the_wait_delivery() -> Result<()> {
    fixture(async |pool| {
        let home = tempfile::tempdir()?;
        let wakes = Arc::new(Wakes::default());
        let mut parts = parts(home.path(), Some(pool), Some(&wakes));
        let idle = Arc::strong_count(&wakes);

        let mut served = empty_door();
        publish_waits(&mut served, &mut parts, MACHINE, true);
        assert!(owns_waits(&parts), "a started worker owns the waits");
        assert!(Arc::strong_count(&wakes) > idle, "the worker is running");
        drop(served);

        tokio::time::timeout(LIMIT, async {
            while Arc::strong_count(&wakes) > idle {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    })
}

#[test]
fn a_door_without_the_cut_leaves_the_waits_to_the_worker() -> Result<()> {
    fixture(async |pool| {
        let home = tempfile::tempdir()?;
        let wakes = Arc::new(Wakes::default());
        let mut parts = parts(home.path(), Some(Arc::clone(&pool)), Some(&wakes));
        let idle = Arc::strong_count(&wakes);
        let wait = released_wait(&pool, "dormant").await?;

        let mut served = empty_door();
        publish_waits(&mut served, &mut parts, MACHINE, false);

        assert!(parts.extensions.get::<WaitsOwner>().is_none());
        assert!(served.waits.is_none());
        assert_eq!(Arc::strong_count(&wakes), idle);
        assert_eq!(stored(&pool, &wait).await?, (false, 0));
        Ok(())
    })
}

#[tokio::test]
async fn a_cut_door_without_its_pieces_reports_the_waits_unavailable() -> Result<()> {
    let home = tempfile::tempdir()?;
    let wakes = Arc::new(Wakes::default());
    let armed = lazy_pool()?;
    armed.rebind_fence(WriteFence::new(TOKEN, 1));
    for (missing, pool, dispatcher) in [
        ("dispatcher", Some(armed), None),
        ("armed fence", Some(lazy_pool()?), Some(&wakes)),
        ("pool", None, Some(&wakes)),
    ] {
        let mut parts = parts(home.path(), pool, dispatcher);
        let mut served = empty_door();
        publish_waits(&mut served, &mut parts, MACHINE, true);
        assert!(
            matches!(
                parts.extensions.get::<WaitsOwner>().as_deref(),
                Some(WaitsOwner::Unavailable(_))
            ),
            "missing {missing}"
        );
        assert!(served.waits.is_none(), "missing {missing}");
    }
    Ok(())
}

#[tokio::test]
async fn a_cut_door_without_its_inputs_reports_the_waits_unavailable() -> Result<()> {
    for requested in [false, true] {
        let home = tempfile::tempdir()?;
        let wakes = Arc::new(Wakes::default());
        let mut parts = parts(home.path(), None, Some(&wakes));
        let idle = Arc::strong_count(&wakes);

        install_with_processor(
            &FamilyContext::unconfigured(),
            &mut parts,
            false,
            requested,
            false,
        )
        .await?;

        let refused = match parts.extensions.get::<WaitsOwner>().as_deref() {
            Some(WaitsOwner::Unavailable(reason)) => Some(*reason),
            Some(WaitsOwner::Native) => anyhow::bail!("a refused door owns the waits"),
            None => None,
        };
        assert_eq!(
            refused,
            requested.then_some("coordination waits require complete hook door inputs")
        );
        assert_eq!(Arc::strong_count(&wakes), idle, "no worker started");
        assert!(parts.extensions.get::<HookDoorHandoff>().is_none());
    }
    Ok(())
}

struct AgentsFamily;

impl RouteFamily<()> for AgentsFamily {
    fn name(&self) -> &'static str {
        "agents"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<()> {
        axum::Router::new()
    }
}

/// The start list the production table leaves the worker, or None when it refuses startup.
fn start_list(owner: Option<WaitsOwner>, backend: RouteBackend) -> Result<Option<Vec<StartEntry>>> {
    let home = tempfile::tempdir()?;
    let mut parts = parts(home.path(), None, None);
    if let Some(owner) = owner {
        parts.extensions.insert(owner);
    }
    let ctx = FamilyContext::new(parts);
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .context("fresh fixture pid file")?;
    let config =
        BackendConfig::from_command_json(home.path(), Some(r#"["/bin/sh","-c","exit 0"]"#))?;
    let activation = [ActivationEntry::<()> {
        family: &AgentsFamily,
        backend,
    }];
    Ok(
        BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust)
            .with_owner_table(OWNER_TABLE, &activation, &ctx)
            .ok()
            .map(|supervisor| supervisor.service_list().to_vec()),
    )
}

#[test]
fn native_waits_retire_only_the_worker_wait_start() -> Result<()> {
    let expected: Vec<_> = SERVICE_START_ORDER
        .iter()
        .copied()
        .filter(|entry| *entry != StartEntry::CoordinationWaits)
        .collect();
    assert_eq!(
        start_list(Some(WaitsOwner::Native), RouteBackend::Native)?,
        Some(expected)
    );
    Ok(())
}

#[test]
fn waits_without_a_native_owner_stay_with_the_worker() -> Result<()> {
    for backend in [RouteBackend::Proxy, RouteBackend::Native] {
        assert_eq!(
            start_list(None, backend)?,
            Some(SERVICE_START_ORDER.to_vec()),
            "{backend:?}"
        );
    }
    Ok(())
}

#[test]
fn waits_with_no_single_owner_refuse_worker_startup() -> Result<()> {
    for (case, owner, backend) in [
        (
            "the native worker did not start",
            WaitsOwner::Unavailable("fixture"),
            RouteBackend::Native,
        ),
        (
            "the native worker runs beside a proxied family",
            WaitsOwner::Native,
            RouteBackend::Proxy,
        ),
    ] {
        assert_eq!(start_list(Some(owner), backend)?, None, "{case}");
    }
    Ok(())
}
