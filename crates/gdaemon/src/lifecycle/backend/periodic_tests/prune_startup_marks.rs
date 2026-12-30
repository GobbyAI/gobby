use super::*;
use crate::periodic::registry::{AttemptContext, BoundStep, GroupSpec};
use anyhow::{Context, Result, ensure};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use std::io::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

const GROUP: &str = "session-expire";
const STEP: &str = "prune-startup-marks";
const THREAD_HOST_STEP: &str = "prune-thread-hosts";
const LAZY_URL: &str = "postgresql://127.0.0.1:1/startup_marks_test";
const TOKEN: &str = "0123456789abcdef";
const ANCHOR_SECS: u64 = 1_769_817_600; // 2026-01-31 00:00:00 UTC

fn later_clock() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(ANCHOR_SECS + 10 * 86_400)
}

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
        clock: Some(later_clock),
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

fn expiry_group(groups: Vec<GroupSpec>) -> Result<GroupSpec> {
    groups
        .into_iter()
        .find(|group| group.group == GROUP)
        .context("session-expire group")
}

fn step_owners(group: &GroupSpec) -> Vec<(&str, bool)> {
    let mut slots = Vec::new();
    for segment in &group.segments {
        match segment {
            SegmentSpec::Python { steps } => {
                slots.extend(steps.iter().map(|step| (step.as_str(), false)));
            }
            SegmentSpec::Native { step, .. } => slots.push((step.as_str(), true)),
        }
    }
    slots
}

#[tokio::test]
async fn prune_startup_marks_binds_at_the_worker_slot() -> Result<()> {
    let (registry, _) = bind(LAZY_URL, true, RouteBackend::Native)?;
    bound_step(&registry)?;
    let base = expiry_group(crate::periodic::steps::groups())?;
    let bound = expiry_group(registry.groups())?;
    assert_eq!(bound.cadence, base.cadence);
    let slots = step_owners(&bound);
    assert_eq!(
        slots.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        step_owners(&base)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
    );
    assert!(slots.windows(3).any(|window| window
        == [
            ("retire-hook-effects", true),
            (STEP, true),
            (THREAD_HOST_STEP, true),
        ]));
    assert_eq!(
        slots
            .iter()
            .filter(|(name, _)| *name == STEP)
            .copied()
            .collect::<Vec<_>>(),
        [(STEP, true)]
    );
    Ok(())
}

#[tokio::test]
async fn prune_startup_marks_preserves_worker_outside_native_hub() -> Result<()> {
    for (hub, backend) in [
        (true, RouteBackend::Proxy),
        (true, RouteBackend::Compare),
        (false, RouteBackend::Native),
    ] {
        let (registry, _) = bind(LAZY_URL, hub, backend)?;
        assert!(registry.native(STEP).is_none(), "hub={hub} {backend:?}");
        let group = expiry_group(registry.groups())?;
        assert_eq!(
            step_owners(&group)
                .into_iter()
                .filter(|(name, _)| *name == STEP)
                .collect::<Vec<_>>(),
            [(STEP, false)],
            "hub={hub} {backend:?}",
        );
    }
    Ok(())
}

fn with_bound_pruner(
    test: impl FnOnce(
        &mut postgres::Client,
        &tokio::runtime::Runtime,
        Registry,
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
        "CREATE TABLE session_startup_marks (
             machine_id uuid NOT NULL,
             source text NOT NULL,
             external_id text NOT NULL,
             created_at timestamptz NOT NULL,
             cli_pid integer,
             cli_create_time double precision,
             PRIMARY KEY (machine_id, source, external_id)
         );
         GRANT SELECT, DELETE ON session_startup_marks TO gobby_daemon_runtime;
         CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, fencing_epoch bigint NOT NULL);
         GRANT SELECT ON deployment_runtime TO gobby_daemon_runtime;",
    )?;
    admin.execute("INSERT INTO deployment_runtime VALUES ($1, 1)", &[&TOKEN])?;
    let (registry, pool) =
        runtime.block_on(async { bind(database.url(), true, RouteBackend::Native) })?;
    test(&mut admin, &runtime, registry, pool)
}

fn execute(runtime: &tokio::runtime::Runtime, step: &BoundStep) -> NativeOutcome {
    let context = AttemptContext {
        epoch: ConfigEpoch::unpublished(),
        utc_anchor: UNIX_EPOCH + Duration::from_secs(ANCHOR_SECS),
    };
    let (_sender, receiver) = tokio::sync::watch::channel(false);
    runtime.block_on(async { step.run(NativeStop(receiver), Some(&context), None).await })
}

fn seed_old(admin: &mut postgres::Client) -> Result<()> {
    admin.batch_execute(
        "INSERT INTO session_startup_marks VALUES
            ('00000000-0000-0000-0000-000000000001', 'codex', 'old-unpinned', '2026-01-23 23:59:59+00', NULL, NULL),
            ('00000000-0000-0000-0000-000000000002', 'claude', 'old-pinned', '2026-01-23 23:59:59+00', 81, 42.5);",
    )?;
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Mark {
    id: String,
    pid: Option<i32>,
    create_time: Option<f64>,
}

fn survivors(admin: &mut postgres::Client) -> Result<Vec<Mark>> {
    Ok(admin.query(
        "SELECT external_id, cli_pid, cli_create_time FROM session_startup_marks ORDER BY external_id",
        &[],
    )?.into_iter().map(|row| Mark {
        id: row.get(0),
        pid: row.get(1),
        create_time: row.get(2),
    }).collect())
}

#[test]
fn prune_startup_marks_uses_captured_cutoff() -> Result<()> {
    with_bound_pruner(|admin, runtime, registry, _| {
        let step = bound_step(&registry)?;
        seed_old(admin)?;
        admin.batch_execute(
            "INSERT INTO session_startup_marks VALUES
                ('00000000-0000-0000-0000-000000000001', 'claude', 'equal', '2026-01-24 00:00:00+00', 99, 45.25),
                ('00000000-0000-0000-0000-000000000002', 'codex', 'newer', '2026-01-24 00:00:01+00', NULL, NULL);",
        )?;
        let expected = [
            Mark {
                id: "equal".into(),
                pid: Some(99),
                create_time: Some(45.25),
            },
            Mark {
                id: "newer".into(),
                pid: None,
                create_time: None,
            },
        ];
        for _ in 0..2 {
            let outcome = execute(runtime, &step);
            assert!(outcome.ok, "{outcome:?}");
            assert_eq!(survivors(admin)?, expected);
        }
        Ok(())
    })
}

#[test]
fn prune_startup_marks_preserves_rows_after_lease_loss() -> Result<()> {
    with_bound_pruner(|admin, runtime, registry, pool| {
        let step = bound_step(&registry)?;
        seed_old(admin)?;
        let before = survivors(admin)?;
        pool.revoke_fence();
        let (outcome, log) = execute_with_log(runtime, &step)?;
        assert!(!log.contains("WARN"), "{log}");
        assert!(
            !outcome.ok,
            "revoked authority must fail the attempt: {outcome:?}"
        );
        let error = outcome.error.context("lease-loss diagnostic")?;
        assert!(error.contains("stale deployment authority"), "{error}");
        assert_eq!(survivors(admin)?, before);
        Ok(())
    })
}

struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn execute_with_log(
    runtime: &tokio::runtime::Runtime,
    step: &BoundStep,
) -> Result<(NativeOutcome, String)> {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = Arc::clone(&log);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || LogWriter(Arc::clone(&writer)))
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || execute(runtime, step));
    let bytes = log.lock().unwrap();
    Ok((outcome, std::str::from_utf8(&bytes)?.to_owned()))
}

#[test]
fn prune_startup_marks_warns_and_continues_after_store_failure() -> Result<()> {
    with_bound_pruner(|admin, runtime, registry, _| {
        let step = bound_step(&registry)?;
        seed_old(admin)?;
        let before = survivors(admin)?;
        admin.batch_execute(
            "CREATE FUNCTION reject_prune() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'startup-prune-test-private-sentinel'; END;
             $$;
             CREATE TRIGGER reject_prune BEFORE DELETE ON session_startup_marks
                 FOR EACH STATEMENT EXECUTE FUNCTION reject_prune();",
        )?;
        let (outcome, log) = execute_with_log(runtime, &step)?;
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.error.is_none(), "{outcome:?}");
        assert!(outcome.count.is_none(), "{outcome:?}");
        assert_eq!(survivors(admin)?, before);
        assert!(log.contains("WARN"), "{log}");
        assert!(!log.contains("postgres://"), "{log}");
        assert!(!log.contains("postgresql://"), "{log}");
        assert!(
            log.contains("Failed to prune unconsumed session startup marks"),
            "{log}"
        );
        assert!(
            !log.contains("startup-prune-test-private-sentinel"),
            "{log}"
        );
        assert!(
            step_owners(&expiry_group(registry.groups())?)
                .windows(2)
                .any(|window| window == [(STEP, true), (THREAD_HOST_STEP, true)])
        );
        Ok(())
    })
}

#[tokio::test]
async fn prune_thread_hosts_owns_the_existing_slot_only_on_a_native_hub() -> Result<()> {
    let base = expiry_group(crate::periodic::steps::groups())?;
    let base_slots = step_owners(&base);
    let expected_order: Vec<_> = base_slots.iter().map(|(name, _)| *name).collect();
    for (hub, backend, native) in [
        (true, RouteBackend::Native, true),
        (true, RouteBackend::Proxy, false),
        (true, RouteBackend::Compare, false),
        (false, RouteBackend::Native, false),
    ] {
        let (registry, _) = bind(LAZY_URL, hub, backend)?;
        let group = expiry_group(registry.groups())?;
        let slots = step_owners(&group);
        assert_eq!(group.cadence, base.cadence);
        assert_eq!(
            slots.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            expected_order
        );
        assert_eq!(
            slots
                .into_iter()
                .filter(|(name, _)| *name == THREAD_HOST_STEP)
                .collect::<Vec<_>>(),
            [(THREAD_HOST_STEP, native)],
            "hub={hub} {backend:?}"
        );
        assert_eq!(registry.native(THREAD_HOST_STEP).is_some(), native);
        assert_eq!(
            registry
                .advertised_natives(1)
                .iter()
                .filter(|name| name.as_str() == THREAD_HOST_STEP)
                .count(),
            usize::from(native)
        );
    }
    Ok(())
}

fn seed_thread_hosts(admin: &mut postgres::Client) -> Result<()> {
    admin.batch_execute(
        "CREATE TABLE codex_thread_hosts (
             machine_id text NOT NULL,
             external_id text PRIMARY KEY,
             seen_at timestamptz NOT NULL
         );
         CREATE TABLE sessions (
             machine_id text NOT NULL,
             external_id text NOT NULL,
             source text NOT NULL,
             session_type text NOT NULL,
             status text NOT NULL
         );
         GRANT SELECT, DELETE ON codex_thread_hosts TO gobby_daemon_runtime;
         GRANT SELECT ON sessions TO gobby_daemon_runtime;
         INSERT INTO codex_thread_hosts VALUES
             ('one', 'orphan',       '2026-01-23 23:59:59.999999+00'),
             ('one', 'cutoff',       '2026-01-24 00:00:00+00'),
             ('one', 'fresh',        '2026-01-24 00:00:00.000001+00'),
             ('one', 'live',         '2026-01-23 00:00:00+00'),
             ('two', 'cross-machine','2026-01-23 00:00:00+00'),
             ('one', 'ended',        '2026-01-23 00:00:00+00'),
             ('one', 'non-terminal', '2026-01-23 00:00:00+00'),
             ('two', 'other-source', '2026-01-23 00:00:00+00');
         INSERT INTO sessions VALUES
             ('one', 'live',          'codex',  'terminal', 'waiting'),
             ('one', 'cross-machine', 'codex',  'terminal', 'active'),
             ('one', 'ended',         'codex',  'terminal', 'completed'),
             ('one', 'non-terminal',  'codex',  'web',      'active'),
             ('two', 'other-source',  'claude', 'terminal', 'active');",
    )?;
    Ok(())
}

fn thread_hosts(admin: &mut postgres::Client) -> Result<Vec<String>> {
    Ok(admin
        .query(
            "SELECT external_id FROM codex_thread_hosts ORDER BY external_id",
            &[],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}

#[test]
fn prune_thread_hosts_uses_the_attempt_cutoff_and_live_codex_terminal_guard() -> Result<()> {
    with_bound_pruner(|admin, runtime, registry, _| {
        let step = registry
            .native(THREAD_HOST_STEP)
            .context("native thread-host prune")?;
        seed_thread_hosts(admin)?;
        let outcome = execute(runtime, &step);
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(thread_hosts(admin)?, ["cutoff", "fresh", "live"]);
        Ok(())
    })
}

#[test]
fn prune_thread_hosts_preserves_rows_after_lease_loss_or_replacement() -> Result<()> {
    with_bound_pruner(|admin, runtime, registry, pool| {
        let step = registry
            .native(THREAD_HOST_STEP)
            .context("native thread-host prune")?;
        seed_thread_hosts(admin)?;
        let before = thread_hosts(admin)?;
        admin.execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])?;
        let outcome = execute(runtime, &step);
        assert!(!outcome.ok, "replaced authority: {outcome:?}");
        assert_eq!(thread_hosts(admin)?, before);

        admin.execute("UPDATE deployment_runtime SET fencing_epoch = 1", &[])?;
        pool.revoke_fence();
        let outcome = execute(runtime, &step);
        assert!(!outcome.ok, "revoked authority: {outcome:?}");
        assert_eq!(thread_hosts(admin)?, before);
        Ok(())
    })
}

#[test]
fn prune_thread_hosts_failure_leaves_later_expiry_eligible() -> Result<()> {
    with_bound_pruner(|admin, runtime, registry, _| {
        let step = registry
            .native(THREAD_HOST_STEP)
            .context("native thread-host prune")?;
        seed_thread_hosts(admin)?;
        let before = thread_hosts(admin)?;
        admin.batch_execute(
            "CREATE FUNCTION reject_thread_host_prune() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'thread-host-prune-private-sentinel'; END;
             $$;
             CREATE TRIGGER reject_thread_host_prune BEFORE DELETE ON codex_thread_hosts
                 FOR EACH STATEMENT EXECUTE FUNCTION reject_thread_host_prune();",
        )?;
        let (outcome, log) = execute_with_log(runtime, &step)?;
        assert!(outcome.ok && outcome.error.is_none(), "{outcome:?}");
        assert_eq!(thread_hosts(admin)?, before);
        assert!(log.contains("WARN"), "{log}");
        assert!(!log.contains("thread-host-prune-private-sentinel"), "{log}");
        let group = expiry_group(registry.groups())?;
        assert_eq!(
            group.native_error_rule(THREAD_HOST_STEP),
            Some((true, "expire-pass"))
        );
        // This fixture activates hooks. The following sessions step still belongs to the worker.
        assert!(
            step_owners(&group).windows(2).any(
                |window| window == [(THREAD_HOST_STEP, true), ("expire-empty-sessions", false)]
            )
        );
        Ok(())
    })
}
