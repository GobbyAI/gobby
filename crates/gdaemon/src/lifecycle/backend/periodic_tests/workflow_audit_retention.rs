use super::*;
use crate::periodic::registry::{AttemptContext, BoundStep};
use anyhow::{Context, Result, ensure};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use std::time::UNIX_EPOCH;
use tracing_subscriber::layer::SubscriberExt;

const GROUP: &str = "workflow-audit-cleanup";
const STEP: &str = "workflow-audit-retention";
const KEY: &str = "session_lifecycle.workflow_audit_retention_days";
const LAZY_URL: &str = "postgresql://127.0.0.1:1/audit_retention_test";
const TOKEN: &str = "0123456789abcdef";

fn bind(url: &str, hub: bool, backend: RouteBackend) -> Result<(Registry, Arc<Pool>)> {
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new(TOKEN, 1);
    let pool = Arc::new(crate::native_pools::build_serve(url)?.with_fence(fence.clone()));
    let family = construct::family(home.path(), false, Some(Arc::clone(&pool)));
    let families = if backend == RouteBackend::Native {
        BTreeSet::from(["hooks"])
    } else {
        BTreeSet::new()
    };
    let context = NativeContext {
        database_url: url,
        home: home.path(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: Some(&families),
        clock: None,
    };
    let registry = Registry::new(crate::periodic::steps::groups());
    super::super::bind_natives(&registry, NATIVE_STEPS, &context, &families, hub);
    Ok((registry, pool))
}

fn bound_step(registry: &Registry) -> Result<BoundStep> {
    registry.native(STEP).with_context(|| {
        format!("{GROUP}/{STEP} is missing its native binding and still belongs to Python")
    })
}

#[tokio::test]
async fn workflow_audit_retention_binds_at_the_worker_slot() -> Result<()> {
    let (registry, _) = bind(LAZY_URL, true, RouteBackend::Native)?;
    bound_step(&registry)?;
    let base = crate::periodic::steps::groups()
        .into_iter()
        .find(|group| group.group == GROUP)
        .context("declared audit group")?;
    let bound = registry
        .groups()
        .into_iter()
        .find(|group| group.group == GROUP)
        .context("bound audit group")?;
    assert_eq!(bound.cadence, base.cadence);
    let ordinal = base.segments.iter()
        .position(|segment| matches!(segment, SegmentSpec::Python { steps } if steps.iter().any(|step| step == STEP)))
        .context("original Python ordinal")?;
    assert_eq!(bound.segments.len(), base.segments.len());
    assert!(matches!(&bound.segments[ordinal], SegmentSpec::Native { step, .. } if step == STEP));
    assert!(!bound.segments.iter().any(|segment| {
        matches!(segment, SegmentSpec::Python { steps } if steps.iter().any(|step| step == STEP))
    }));
    Ok(())
}

#[tokio::test]
async fn workflow_audit_retention_preserves_worker_outside_native_hub() -> Result<()> {
    for (hub, backend) in [
        (true, RouteBackend::Proxy),
        (true, RouteBackend::Compare),
        (false, RouteBackend::Native),
    ] {
        let (registry, _) = bind(LAZY_URL, hub, backend)?;
        assert!(registry.native(STEP).is_none(), "hub={hub} {backend:?}");
        let group = registry
            .groups()
            .into_iter()
            .find(|group| group.group == GROUP)
            .context("audit worker group")?;
        assert!(
            group.segments.iter().any(|segment| {
                matches!(segment, SegmentSpec::Python { steps } if steps.iter().any(|step| step == STEP))
            }),
            "hub={hub} {backend:?}"
        );
    }
    Ok(())
}

fn with_bound_audit(
    test: impl FnOnce(
        &mut postgres::Client,
        &tokio::runtime::Runtime,
        BoundStep,
        Arc<Pool>,
    ) -> Result<()>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (lazy, _) = runtime.block_on(async { bind(LAZY_URL, true, RouteBackend::Native) })?;
    bound_step(&lazy)?;

    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let database = start_run_database(&guard)?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(
        "CREATE TABLE workflow_audit_log (id integer PRIMARY KEY, \"timestamp\" timestamptz);
         GRANT SELECT, DELETE ON workflow_audit_log TO gobby_daemon_runtime;
         CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, fencing_epoch bigint NOT NULL);
         GRANT SELECT ON deployment_runtime TO gobby_daemon_runtime;",
    )?;
    admin.execute("INSERT INTO deployment_runtime VALUES ($1, 1)", &[&TOKEN])?;
    let (registry, pool) =
        runtime.block_on(async { bind(database.url(), true, RouteBackend::Native) })?;
    test(&mut admin, &runtime, bound_step(&registry)?, pool)
}

fn execute(
    runtime: &tokio::runtime::Runtime,
    step: &BoundStep,
    days: Option<Value>,
) -> NativeOutcome {
    let context = AttemptContext {
        epoch: ConfigEpoch {
            revision: 1,
            active_values: Arc::new(
                days.into_iter()
                    .map(|value| (KEY.to_owned(), value))
                    .collect(),
            ),
        },
        // 2026-01-31 00:00:00 UTC.
        utc_anchor: UNIX_EPOCH + Duration::from_secs(1_769_817_600),
    };
    let (_sender, receiver) = tokio::sync::watch::channel(false);
    runtime.block_on(async { step.run(NativeStop(receiver), Some(&context), None).await })
}

fn survivors(admin: &mut postgres::Client) -> Result<Vec<i32>> {
    Ok(admin
        .query("SELECT id FROM workflow_audit_log ORDER BY id", &[])?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}

fn seed_old(admin: &mut postgres::Client) -> Result<()> {
    admin.execute(
        "INSERT INTO workflow_audit_log VALUES (1, '2026-01-23 00:00:00+00')",
        &[],
    )?;
    Ok(())
}

#[test]
fn workflow_audit_retention_uses_captured_cutoff() -> Result<()> {
    with_bound_audit(|admin, runtime, step, _| {
        admin.batch_execute(
            "INSERT INTO workflow_audit_log VALUES
                (1, '2026-01-27 23:59:59+00'),
                (2, '2026-01-28 00:00:00+00'),
                (3, '2026-01-28 00:00:01+00'),
                (4, '2026-01-26 00:00:00+00');",
        )?;
        for _ in 0..2 {
            let outcome = execute(runtime, &step, Some(json!(3)));
            assert!(outcome.ok, "{outcome:?}");
            assert_eq!(survivors(admin)?, [2, 3]);
        }
        seed_old(admin)?;
        admin
            .batch_execute("ALTER TABLE workflow_audit_log RENAME TO parked_workflow_audit_log")?;
        let outcome = execute(runtime, &step, Some(json!(3)));
        admin
            .batch_execute("ALTER TABLE parked_workflow_audit_log RENAME TO workflow_audit_log")?;
        assert!(outcome.ok && outcome.error.is_none(), "{outcome:?}");
        assert_eq!(survivors(admin)?, [1, 2, 3]);
        Ok(())
    })
}

#[test]
fn workflow_audit_retention_preserves_rows_for_unsafe_values() -> Result<()> {
    with_bound_audit(|admin, runtime, step, _| {
        seed_old(admin)?;
        for value in [
            json!(4_294_967_296_u64),
            json!(0),
            json!(-1),
            json!("malformed"),
        ] {
            let outcome = execute(runtime, &step, Some(value.clone()));
            assert!(outcome.ok, "{value}: {outcome:?}");
            assert_eq!(survivors(admin)?, [1], "config {value}");
        }
        let outcome = execute(runtime, &step, None);
        assert!(outcome.ok, "{outcome:?}");
        assert!(survivors(admin)?.is_empty());
        Ok(())
    })
}

#[test]
fn workflow_audit_retention_preserves_rows_after_lease_loss() -> Result<()> {
    with_bound_audit(|admin, runtime, step, pool| {
        seed_old(admin)?;
        pool.revoke_fence();
        assert_stale(execute(runtime, &step, Some(json!(3))))?;
        assert_eq!(survivors(admin)?, [1]);
        Ok(())
    })
}

fn assert_stale(outcome: NativeOutcome) -> Result<()> {
    assert!(!outcome.ok, "lost lease reported success: {outcome:?}");
    let error = outcome.error.context("lease-loss diagnostic")?;
    assert!(error.contains("stale deployment authority"), "{error}");
    Ok(())
}

#[test]
fn workflow_audit_retention_checks_the_lease_even_without_a_delete() -> Result<()> {
    with_bound_audit(|admin, runtime, step, pool| {
        seed_old(admin)?;
        pool.revoke_fence();
        assert_stale(execute(runtime, &step, Some(json!(0))))?;
        pool.rebind_fence(WriteFence::new(TOKEN, 2));
        assert_stale(execute(runtime, &step, Some(json!(0))))?;
        assert_eq!(survivors(admin)?, [1]);
        Ok(())
    })
}

#[test]
fn workflow_audit_retention_refuses_a_superseded_epoch() -> Result<()> {
    with_bound_audit(|admin, runtime, step, _| {
        seed_old(admin)?;
        admin.execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])?;
        assert_stale(execute(runtime, &step, Some(json!(3))))?;
        assert_eq!(survivors(admin)?, [1]);
        Ok(())
    })
}

struct RevokeAfterPrune(Arc<Pool>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RevokeAfterPrune {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        // The removal count is logged synchronously after the DELETE commits.
        if event.metadata().fields().field("removed").is_some() {
            self.0.revoke_fence();
        }
    }
}

#[test]
fn workflow_audit_retention_reports_lease_loss_after_commit() -> Result<()> {
    with_bound_audit(|admin, runtime, step, pool| {
        seed_old(admin)?;
        let subscriber = tracing_subscriber::registry().with(RevokeAfterPrune(Arc::clone(&pool)));
        let outcome = tracing::subscriber::with_default(subscriber, || {
            execute(runtime, &step, Some(json!(3)))
        });
        assert!(survivors(admin)?.is_empty(), "the delete committed");
        assert!(pool.capture_fence_for(&WriteFence::new(TOKEN, 1)).is_none());
        assert_stale(outcome)
    })
}
