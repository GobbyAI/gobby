//! A native step that writes through the serve pool checks its lease at the start of every
//! run, not only when it is built (#27285). A run that starts or ends without the lease
//! deletes nothing more and reports the loss; the next run under a restored lease works.

use super::*;
use crate::lifecycle::worker_channel::{attach, read_frame};
use crate::lifecycle::worker_exchange::{ExchangeDriver, StopFlag};
use crate::lifecycle::worker_handshake::MAX_DOMAIN_OP_REQUEST_BYTES;
use crate::lifecycle::worker_ops::{WorkerOpClient, WorkerOps};
use crate::periodic::registry::AttemptContext;
use crate::periodic::unhealthy_agents::RECONCILE_OP;
use crate::periodic::unhealthy_agents::tests::{run_cleanup, sweep_host};
use anyhow::{Context, Result, ensure};
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, config_channel};
use gobby_core::periodic::NativeFuture;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use postgres::fallible_iterator::FallibleIterator as _;
use std::convert::Infallible;
use std::time::SystemTime;
use tokio::io::AsyncWriteExt as _;

const TOKEN: &str = "run-lease-fixture";
const MACHINE: &str = "27285000-0000-4000-8000-000000000002";
const STORAGE: &str = "comms_attachments";
const LOST: &str = "lost lease";

const COMMS: &str = "comms-messages";
const COMMS_FILES: &str = "comms-message-attachment-files";
const COMMS_OLD: &str = "comms-old-attachments";
const DEFINITIONS: &str = "soft-deleted-definition-purge";
const UNHEALTHY: &str = "unhealthy-agents";
const IN_DOUBT_OP: &str = "terminal_spawns_in_doubt";

/// A closed delivery. The sweep under a restored lease ends the seeded run and hands it off.
struct Closed;

impl CompletionDelivery for Closed {
    fn deliver_completion(
        &self,
        _: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async { Err(CompletionRefusal::AdmissionClosed) })
    }
}

/// Each step under test, the rows seeded for it, and the count of those it has yet to handle.
/// Comms is last because its files are counted beside every step.
const STEPS: [(&str, i64, &str); 7] = [
    (
        "skill-retention-purge",
        1,
        "SELECT count(*) FROM skills WHERE name = 'run-lease'",
    ),
    (
        "compact-workflow-prune",
        1,
        "SELECT count(*) FROM agent_step_instances WHERE agent_name = 'run-lease'",
    ),
    (
        DEFINITIONS,
        2,
        "SELECT (SELECT count(*) FROM rule_definitions WHERE name = 'run-lease')
              + (SELECT count(*) FROM session_variable_defaults WHERE name = 'run-lease')",
    ),
    (
        "hook-receipt-retention",
        2,
        "SELECT (SELECT count(*) FROM hook_receipt_effects
                  WHERE session_id = '27285000-0000-4000-8000-000000000005')
              + (SELECT count(*) FROM hook_force_continue_budgets
                  WHERE session_id = '27285000-0000-4000-8000-000000000005')",
    ),
    (
        "retire-hook-effects",
        2,
        "SELECT (SELECT count(*) FROM hook_receipt_effects
                  WHERE session_id = '27285000-0000-4000-8000-000000000004'
                    AND state = 'prepared')
              + (SELECT count(*) FROM hook_force_continue_budgets
                  WHERE session_id = '27285000-0000-4000-8000-000000000004')",
    ),
    (
        "unhealthy-agents",
        1,
        "SELECT count(*) FROM agent_runs WHERE status = 'running'",
    ),
    (COMMS, 1, "SELECT count(*) FROM comms_messages"),
];

/// Session 04 is expired and 05 is active. Everything else is past its step's cutoff.
const SEED: &str = "
INSERT INTO users (id, email, name, password_hash) VALUES
  ('27285000-0000-4000-8000-000000000001', 'run-lease@example.test', 'Synthetic', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id) VALUES
  ('27285000-0000-4000-8000-000000000002', 'run-lease', '27285000-0000-4000-8000-000000000001');
INSERT INTO projects (id, name) VALUES
  ('27285000-0000-4000-8000-000000000003', 'run-lease');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, updated_at) VALUES
  ('27285000-0000-4000-8000-000000000004', 'run-lease-expired',
   '27285000-0000-4000-8000-000000000002', 'codex', '27285000-0000-4000-8000-000000000003',
   'expired', now() - interval '2 days'),
  ('27285000-0000-4000-8000-000000000005', 'run-lease-active',
   '27285000-0000-4000-8000-000000000002', 'codex', '27285000-0000-4000-8000-000000000003',
   'active', now());
INSERT INTO skills (id, name, description, content, deleted_at) VALUES
  (gen_random_uuid(), 'run-lease', 'synthetic', 'synthetic', now() - interval '40 days');
INSERT INTO session_variables (session_id, variables) VALUES
  ('27285000-0000-4000-8000-000000000004', '{\"handoff_source\": \"compact\"}');
INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json) VALUES
  (gen_random_uuid(), '27285000-0000-4000-8000-000000000004', 'run-lease', '{}');
INSERT INTO rule_definitions (id, name, definition_json, deleted_at) VALUES
  (gen_random_uuid(), 'run-lease', '{}', now() - interval '40 days');
INSERT INTO session_variable_defaults (id, name, deleted_at) VALUES
  (gen_random_uuid(), 'run-lease', now() - interval '40 days');
INSERT INTO hook_receipt_effects
  (receipt_id, original_envelope_id, current_envelope_id, session_id, state, transition_at) VALUES
  (gen_random_uuid(), 'retire', 'retire', '27285000-0000-4000-8000-000000000004',
   'prepared', now()),
  (gen_random_uuid(), 'prune', 'prune', '27285000-0000-4000-8000-000000000005',
   'acknowledged', now() - interval '2 days');
INSERT INTO hook_force_continue_budgets (session_id, execution_num, updated_at) VALUES
  ('27285000-0000-4000-8000-000000000004', 1, now()),
  ('27285000-0000-4000-8000-000000000005', 1, now() - interval '2 days');
INSERT INTO agent_runs
  (id, machine_id, parent_session_id, provider, prompt, status, started_at, timeout_seconds) VALUES
  (gen_random_uuid(), '27285000-0000-4000-8000-000000000002',
   '27285000-0000-4000-8000-000000000005', 'fixture', '', 'running',
   now() - interval '150 seconds', 30);
INSERT INTO comms_channels (id, channel_type, name) VALUES
  ('27285000-0000-4000-8000-000000000006', 'slack', 'run-lease');
INSERT INTO comms_messages (id, channel_id, direction, content, created_at) VALUES
  ('27285000-0000-4000-8000-000000000007', '27285000-0000-4000-8000-000000000006',
   'inbound', 'synthetic', now() - interval '40 days');
";

/// What one run left behind and reported.
#[derive(Debug, PartialEq)]
struct Observed {
    step: &'static str,
    rows: i64,
    files: usize,
    ok: bool,
    error: Option<String>,
}

struct Fixture<'a> {
    admin: &'a mut postgres::Client,
    runtime: &'a tokio::runtime::Runtime,
    registry: Registry,
    pool: Arc<Pool>,
    storage: PathBuf,
    stop: watch::Sender<bool>,
    /// The serving worker's client. There is none until a test sends one.
    worker: watch::Sender<Option<WorkerOpClient>>,
}

impl Fixture<'_> {
    fn begin(&self, step: &str) -> Result<NativeFuture> {
        self.begin_with_epoch(step, ConfigEpoch::unpublished())
    }

    fn begin_with_epoch(&self, step: &str, epoch: ConfigEpoch) -> Result<NativeFuture> {
        let bound = self
            .registry
            .native(step)
            .with_context(|| format!("{step} is bound"))?;
        let attempt = AttemptContext {
            epoch,
            utc_anchor: SystemTime::now(),
        };
        Ok(bound.run(NativeStop(self.stop.subscribe()), Some(&attempt), None))
    }

    fn run(&mut self, step: &'static str) -> Result<Observed> {
        let run = self.begin(step)?;
        let outcome = self.runtime.block_on(run);
        self.observe(step, outcome)
    }

    fn observe(&mut self, step: &'static str, outcome: NativeOutcome) -> Result<Observed> {
        Ok(Observed {
            step,
            rows: self.rows(step)?,
            files: std::fs::read_dir(&self.storage)?.count(),
            ok: outcome.ok,
            error: outcome.error.map(|error| {
                if error.contains("stale deployment authority") {
                    LOST.to_owned()
                } else {
                    error
                }
            }),
        })
    }

    fn rows(&mut self, step: &str) -> Result<i64> {
        let (_, _, left) = STEPS
            .iter()
            .find(|(name, ..)| *name == step)
            .with_context(|| format!("{step} is in the table"))?;
        Ok(self.admin.query_one(*left, &[])?.get(0))
    }

    fn set_epoch(&mut self, epoch: i64) -> Result<()> {
        self.admin.execute(
            "UPDATE deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2",
            &[&epoch, &TOKEN],
        )?;
        Ok(())
    }
}

/// Binds the steps over one armed serve pool on a migrated database with [`SEED`] planted.
/// The runtime has a single blocking thread, so a test can hold back the comms unlink.
fn with_bound_steps(test: impl FnOnce(&mut Fixture<'_>) -> Result<()>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()?;
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let home = tempfile::tempdir()?;
    let storage = home.path().join(STORAGE);
    std::fs::create_dir(&storage)?;
    std::fs::write(home.path().join("machine_id"), MACHINE)?;
    let file = storage.join("old.txt");
    std::fs::write(&file, "synthetic")?;

    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(SEED)?;
    admin.execute(
        "INSERT INTO comms_attachments (id, machine_id, message_id, filename, local_path)
         VALUES (gen_random_uuid(), '27285000-0000-4000-8000-000000000002',
                 '27285000-0000-4000-8000-000000000007', 'old.txt', $1)",
        &[&file.to_str().context("a UTF-8 home")?],
    )?;
    admin.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'synthetic')",
        &[&TOKEN],
    )?;

    let entries: Vec<_> = NATIVE_STEPS
        .iter()
        .filter(|entry| {
            [COMMS_FILES, COMMS_OLD].contains(&entry.step)
                || STEPS.iter().any(|(step, ..)| *step == entry.step)
        })
        .copied()
        // Dormant in production: only this fixture switches these cuts on.
        .map(|entry| match entry.step {
            COMMS_OLD => entry.cut("CP-WAVE5-CUT", |_, _| true),
            "compact-workflow-prune" => entry.cut("CP-WAVE4-CUT", |_, _| true),
            _ => entry,
        })
        .collect();
    let families: BTreeSet<_> = entries.iter().filter_map(|entry| entry.family).collect();
    let fence = WriteFence::new(TOKEN, 1);
    let (worker, current_worker) = watch::channel(None);
    let (registry, pool) = runtime.block_on(async {
        let pool =
            Arc::new(crate::native_pools::build_serve(database.url())?.with_fence(fence.clone()));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut extensions = Extensions::new();
        extensions.insert(sweep_host());
        extensions.insert(run_cleanup(&pool, home.path(), Arc::new(Closed)));
        extensions.insert(WorkerOps::new(current_worker));
        let family = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let context = NativeContext {
            database_url: database.url(),
            home: home.path(),
            fence: Some(&fence),
            family: Some(&family),
            native_families: Some(&families),
            clock: None,
        };
        let registry = Registry::new(crate::periodic::steps::groups());
        super::super::bind_natives(&registry, &entries, &context, &families, true);
        anyhow::Ok((registry, pool))
    })?;
    let (stop, _) = watch::channel(false);
    test(&mut Fixture {
        worker,
        admin: &mut admin,
        runtime: &runtime,
        registry,
        pool,
        storage,
        stop,
    })
}

/// Runs every step once without the lease and once with it back; what was observed, then what
/// is expected.
fn lose_then_restore(
    lose: impl Fn(&mut Fixture<'_>) -> Result<()>,
    restore: impl Fn(&mut Fixture<'_>) -> Result<()>,
) -> Result<(Vec<Observed>, Vec<Observed>)> {
    let (mut observed, mut expected) = (Vec::new(), Vec::new());
    with_bound_steps(|fixture| {
        for (step, seeded, _) in STEPS {
            assert_eq!(fixture.rows(step)?, seeded, "{step}: its rows are seeded");
            lose(fixture)?;
            observed.push(fixture.run(step)?);
            expected.push(Observed {
                step,
                rows: seeded,
                files: 1,
                ok: false,
                error: Some(LOST.to_owned()),
            });
            restore(fixture)?;
            observed.push(fixture.run(step)?);
            expected.push(Observed {
                step,
                rows: 0,
                files: usize::from(step != COMMS),
                ok: true,
                error: None,
            });
        }
        Ok(())
    })?;
    Ok((observed, expected))
}

/// One unhealthy-agents pass that writes nothing: the worker ops it called and what it left.
#[derive(Debug, PartialEq)]
struct WorkerPass {
    ops: Vec<String>,
    count: Option<u64>,
    run_unchanged: bool,
    observed: Observed,
}

/// Answers every worker op of a pass and records its name. With `revoke`, the pool is revoked
/// before the first answer.
async fn answer_ops(
    peer: &mut tokio::net::UnixStream,
    ops: &mut Vec<String>,
    revoke: Option<&Pool>,
) -> Result<Infallible> {
    loop {
        let frame = read_frame(peer, MAX_DOMAIN_OP_REQUEST_BYTES)
            .await
            .map_err(|_| anyhow::anyhow!("read a worker request"))?;
        let request: Value = serde_json::from_slice(&frame)?;
        let op = request["body"]["op"].as_str().context("a named op")?;
        ops.push(op.to_owned());
        if let Some(pool) = revoke {
            pool.revoke_fence();
        }
        let result = match op {
            IN_DOUBT_OP => json!([]),
            RECONCILE_OP => json!({"available": true, "cleaned": 1}),
            other => anyhow::bail!("unexpected worker op {other}"),
        };
        let reply = serde_json::to_vec(&json!({
            "protocol_version": WORKER_PROTOCOL_VERSION,
            "generation": request["generation"],
            "operation_id": request["operation_id"],
            "result": result,
        }))?;
        peer.write_u32(u32::try_from(reply.len())?).await?;
        peer.write_all(&reply).await?;
    }
}

/// Runs unhealthy agents once over a real worker link. The running run has a terminal, so the
/// pass asks the worker about it, and recovery owns the run, so the pass leaves it alone.
fn pass_without_writes(lose: bool) -> Result<WorkerPass> {
    const RUN: &str = "SELECT to_jsonb(agent_runs)::text FROM agent_runs";
    let mut seen = None;
    with_bound_steps(|fixture| {
        fixture.admin.batch_execute(
            "INSERT INTO terminals
               (id, backend, ownership, state, spawn_key, machine_id, project_id) VALUES
               ('27285000-0000-4000-8000-000000000008', 'native', 'gobby', 'pending', 'run-lease',
                '27285000-0000-4000-8000-000000000002', '27285000-0000-4000-8000-000000000003');
             UPDATE agent_runs SET terminal_id = '27285000-0000-4000-8000-000000000008',
               resume_metadata_json = '{\"reconciliation_pending\": true}';",
        )?;
        let before: String = fixture.admin.query_one(RUN, &[])?.get(0);
        let run = fixture.begin(UNHEALTHY)?;
        let mut ops = Vec::new();
        let outcome = fixture.runtime.block_on(async {
            let mut spawn = attach(WorkerSession::new(1).expect("a nonzero generation"))?;
            let peer = std::os::unix::net::UnixStream::from(spawn.child_fds.remove(0));
            peer.set_nonblocking(true)?;
            let mut peer = tokio::net::UnixStream::from_std(peer)?;
            let (retire, _retires) = tokio::sync::mpsc::unbounded_channel();
            let (driver, exchange) = ExchangeDriver::spawn(
                spawn.attachment.link,
                spawn.attachment.session,
                retire.clone(),
            );
            let client =
                WorkerOpClient::new(exchange, driver.generation(), StopFlag::new(), retire);
            fixture.worker.send_replace(Some(client));
            let revoke = lose.then_some(fixture.pool.as_ref());
            tokio::select! {
                outcome = run => Ok(outcome),
                answers = answer_ops(&mut peer, &mut ops, revoke) => match answers? {},
            }
        });
        let outcome: NativeOutcome = outcome.map_err(|error: anyhow::Error| error)?;
        let after: String = fixture.admin.query_one(RUN, &[])?.get(0);
        seen = Some(WorkerPass {
            ops,
            count: outcome.count,
            run_unchanged: before == after,
            observed: fixture.observe(UNHEALTHY, outcome)?,
        });
        Ok(())
    })?;
    seen.context("the pass ran")
}

/// The pool is revoked before the hub's epoch moves, so only the check at run can refuse.
#[test]
fn a_revoked_pool_stops_every_step_until_it_is_rebound() -> Result<()> {
    let (observed, expected) = lose_then_restore(
        |fixture| {
            fixture.pool.revoke_fence();
            Ok(())
        },
        |fixture| {
            fixture.pool.rebind_fence(WriteFence::new(TOKEN, 1));
            Ok(())
        },
    )?;
    assert_eq!(observed, expected, "without the lease, then with it back");
    Ok(())
}

/// The pool still holds the old fence, so the check at run passes and the write is refused.
#[test]
fn a_raised_epoch_stops_every_step_until_it_is_restored() -> Result<()> {
    let (observed, expected) = lose_then_restore(
        |fixture| fixture.set_epoch(2),
        |fixture| fixture.set_epoch(1),
    )?;
    assert_eq!(observed, expected, "without the lease, then with it back");
    Ok(())
}

/// The pool is armed for the next lease, so a check that it is armed at all passes. Steps built
/// under the old lease must still refuse.
#[test]
fn a_step_of_an_old_lease_does_nothing_under_the_next_one() -> Result<()> {
    let (observed, expected) = lose_then_restore(
        |fixture| {
            fixture.set_epoch(2)?;
            fixture.pool.rebind_fence(WriteFence::new(TOKEN, 2));
            Ok(())
        },
        |fixture| {
            fixture.set_epoch(1)?;
            fixture.pool.rebind_fence(WriteFence::new(TOKEN, 1));
            Ok(())
        },
    )?;
    assert_eq!(observed, expected, "under the next lease, then its own");
    Ok(())
}

/// Nothing is refused in this pass, because it writes nothing. Only a check of the lease itself
/// can keep the worker op from being called.
#[test]
fn a_lease_lost_in_a_pass_without_writes_stops_the_worker_op() -> Result<()> {
    let lost = pass_without_writes(true)?;
    let control = pass_without_writes(false)?;

    let expected = |ops: &[&str], count, ok, error: Option<&str>| WorkerPass {
        ops: ops.iter().map(|op| (*op).to_owned()).collect(),
        count,
        run_unchanged: true,
        observed: Observed {
            step: UNHEALTHY,
            rows: 1,
            files: 1,
            ok,
            error: error.map(str::to_owned),
        },
    };
    assert_eq!(
        [lost, control],
        [
            expected(&[IN_DOUBT_OP], None, false, Some(LOST)),
            expected(&[IN_DOUBT_OP, RECONCILE_OP], Some(1), true, None),
        ],
        "the lease lost during the pass, then kept"
    );
    Ok(())
}

/// One kind's failure fails the run, and the other kinds are still purged.
#[test]
fn definition_purge_reports_an_ordinary_database_failure() -> Result<()> {
    with_bound_steps(|fixture| {
        fixture
            .admin
            .batch_execute("REVOKE DELETE ON rule_definitions FROM gobby_daemon_runtime")?;
        let failed = fixture.run(DEFINITIONS)?;
        fixture
            .admin
            .batch_execute("GRANT DELETE ON rule_definitions TO gobby_daemon_runtime")?;
        let control = fixture.run(DEFINITIONS)?;

        assert_eq!((failed.rows, failed.ok), (1, false), "{failed:?}");
        let error = failed.error.context("the failure is reported")?;
        assert_ne!(error, LOST, "the lease was live");
        assert_eq!(
            (control.rows, control.ok, control.error),
            (0, true, None),
            "the next run purges the kind that failed"
        );
        Ok(())
    })
}

#[test]
fn comms_keeps_its_files_when_the_commit_fails() -> Result<()> {
    with_bound_steps(|fixture| {
        fixture.admin.batch_execute(
            "CREATE FUNCTION public.refuse_commit() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN RAISE EXCEPTION 'synthetic commit refusal'; END $$;
             CREATE CONSTRAINT TRIGGER refuse_commit AFTER DELETE ON comms_messages
               DEFERRABLE INITIALLY DEFERRED
               FOR EACH ROW EXECUTE FUNCTION public.refuse_commit();",
        )?;
        let failed = fixture.run(COMMS)?;
        fixture
            .admin
            .batch_execute("DROP TRIGGER refuse_commit ON comms_messages")?;
        let control = fixture.run(COMMS)?;

        assert_eq!(
            (failed.rows, failed.files, failed.ok),
            (1, 1, false),
            "{failed:?}"
        );
        let error = failed.error.context("the failure is reported")?;
        assert_ne!(error, LOST, "the lease was live");
        assert_eq!(
            (control.rows, control.files, control.ok, control.error),
            (0, 0, true, None),
            "the next run removes the message and its file"
        );
        Ok(())
    })
}

#[cfg(unix)]
fn age_attachment(path: &std::path::Path) -> Result<()> {
    let old = SystemTime::now() - std::time::Duration::from_secs(40 * 24 * 60 * 60);
    std::fs::File::open(path)?.set_times(std::fs::FileTimes::new().set_modified(old))?;
    Ok(())
}

#[cfg(unix)]
fn run_comms_retention(fixture: &mut Fixture<'_>) -> Result<()> {
    let messages = fixture.run(COMMS)?;
    assert!(messages.ok, "{messages:?}");
    let files = fixture.runtime.block_on(fixture.begin(COMMS_FILES)?);
    assert!(files.ok, "{:?}", files.error);
    Ok(())
}

#[cfg(unix)]
#[test]
fn comms_sweeps_only_aged_unreferenced_attachments_in_the_managed_root() -> Result<()> {
    with_bound_steps(|fixture| {
        let storage = &fixture.storage;
        let legacy_orphan = storage.join("legacy-orphan.txt");
        let publication_dir = storage.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&publication_dir)?;
        let staged_orphan = publication_dir.join(uuid::Uuid::new_v4().to_string());
        let young_publication_dir = storage.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&young_publication_dir)?;
        let young_publication = young_publication_dir.join(uuid::Uuid::new_v4().to_string());
        let young = storage.join("young.txt");
        let retained = storage.join("retained.txt");
        let outside = tempfile::tempdir()?;
        let outside_attachment = outside.path().join(uuid::Uuid::new_v4().to_string());
        let link = storage.join(uuid::Uuid::new_v4().to_string());
        std::os::unix::fs::symlink(outside.path(), &link)?;
        for path in [
            &legacy_orphan,
            &staged_orphan,
            &retained,
            &young,
            &young_publication,
            &outside_attachment,
        ] {
            std::fs::write(path, b"attachment fixture")?;
        }
        for path in [&legacy_orphan, &staged_orphan, &retained, &publication_dir] {
            age_attachment(path)?;
        }
        age_attachment(&outside_attachment)?;
        age_attachment(outside.path())?;

        let message_id = uuid::Uuid::new_v4();
        let retained_path = retained.to_str().context("a UTF-8 attachment path")?;
        fixture.admin.execute(
            "INSERT INTO comms_messages (id, channel_id, direction, content)
             SELECT $1, channel_id, direction, content FROM comms_messages",
            &[&message_id],
        )?;
        fixture.admin.execute(
            "INSERT INTO comms_attachments
               (id, machine_id, message_id, filename, content_type, local_path, size_bytes)
             VALUES (gen_random_uuid(), '27285000-0000-4000-8000-000000000002',
                     $1, 'retained.txt', 'text/plain', $2, $3)",
            &[
                &message_id,
                &retained_path,
                &i32::try_from(std::fs::metadata(&retained)?.len())?,
            ],
        )?;
        let attachments = fixture
            .runtime
            .block_on(gobby_comms::store::message_attachments(
                &fixture.pool,
                uuid::Uuid::parse_str(MACHINE)?,
                message_id,
            ))?;
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].filename, "retained.txt");
        assert_eq!(attachments[0].content_type, "text/plain");
        assert_eq!(attachments[0].local_path.as_deref(), Some(retained_path));

        for _ in 0..2 {
            run_comms_retention(fixture)?;
            assert!(!fixture.storage.join("old.txt").exists());
            assert!(young.is_file());
            assert!(young_publication.is_file());
            assert!(retained.is_file());
            assert!(outside_attachment.is_file());
            assert!(std::fs::symlink_metadata(&link)?.is_symlink());
            assert!(
                !legacy_orphan.exists(),
                "aged flat orphan survives retention"
            );
            assert!(
                !staged_orphan.exists(),
                "aged staged orphan survives retention"
            );
        }
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn comms_retention_uses_one_age_and_the_configured_batch_limit() -> Result<()> {
    with_bound_steps(|fixture| {
        let orphans = [fixture.storage.join("one"), fixture.storage.join("two")];
        for orphan in &orphans {
            std::fs::write(orphan, b"old unreferenced attachment")?;
            age_attachment(orphan)?;
        }
        let run = |days: i64| -> Result<()> {
            let epoch = ConfigEpoch {
                revision: days,
                active_values: Arc::new(serde_json::Map::from_iter([
                    ("communications.retention_days".to_owned(), days.into()),
                    ("communications.retention_batch_limit".to_owned(), 1.into()),
                ])),
            };
            let result = fixture
                .runtime
                .block_on(fixture.begin_with_epoch(COMMS, epoch)?);
            assert!(result.ok, "{:?}", result.error);
            Ok(())
        };

        let row_attachment = fixture.storage.join("old.txt");
        run(50)?;
        assert!(row_attachment.is_file());
        assert!(orphans.iter().all(|orphan| orphan.is_file()));
        run(30)?;
        assert!(!row_attachment.exists());
        assert_eq!(orphans.iter().filter(|orphan| orphan.is_file()).count(), 1);
        run(30)?;
        assert!(orphans.iter().all(|orphan| !orphan.exists()));
        Ok(())
    })
}

/// The step sweeps on its own: no message step runs first, and it deletes no message.
#[cfg(unix)]
#[test]
fn comms_old_attachments_sweeps_alone_and_only_under_its_lease() -> Result<()> {
    with_bound_steps(|fixture| {
        let orphan = fixture.storage.join("orphan.txt");
        let young = fixture.storage.join("young.txt");
        let retained = fixture.storage.join("old.txt");
        for path in [&orphan, &young] {
            std::fs::write(path, b"attachment fixture")?;
        }
        for path in [&orphan, &retained] {
            age_attachment(path)?;
        }

        fixture.pool.revoke_fence();
        let lost = fixture.runtime.block_on(fixture.begin(COMMS_OLD)?);
        assert!(!lost.ok, "the step ran without its lease");
        let error = lost.error.context("the loss is reported")?;
        assert!(error.contains("stale deployment authority"), "{error}");
        assert!(orphan.is_file(), "a file was removed without the lease");

        fixture.pool.rebind_fence(WriteFence::new(TOKEN, 1));
        let swept = fixture.runtime.block_on(fixture.begin(COMMS_OLD)?);
        assert!(swept.ok, "{:?}", swept.error);
        assert!(!orphan.exists(), "the aged orphan is removed");
        assert!(young.is_file(), "a young file stays");
        assert!(retained.is_file(), "a file that a row names stays");
        assert_eq!(fixture.rows(COMMS)?, 1, "no message is deleted");
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn comms_old_attachments_uses_the_configured_age_and_batch_limit() -> Result<()> {
    with_bound_steps(|fixture| {
        let orphans = [fixture.storage.join("one"), fixture.storage.join("two")];
        for orphan in &orphans {
            std::fs::write(orphan, b"old unreferenced attachment")?;
            age_attachment(orphan)?;
        }
        let mut left = Vec::new();
        for days in [50, 30, 30] {
            let epoch = ConfigEpoch {
                revision: days,
                active_values: Arc::new(serde_json::Map::from_iter([
                    ("communications.retention_days".to_owned(), days.into()),
                    ("communications.retention_batch_limit".to_owned(), 1.into()),
                ])),
            };
            let run = fixture.begin_with_epoch(COMMS_OLD, epoch)?;
            let result = fixture.runtime.block_on(run);
            assert!(result.ok, "{:?}", result.error);
            left.push(orphans.iter().filter(|orphan| orphan.is_file()).count());
        }
        assert_eq!(left, [2, 1, 0], "kept by age, then one file per run");
        Ok(())
    })
}

/// The runtime's one blocking thread is held, so the step waits between its commit and its
/// unlink while the pool is revoked.
#[test]
fn comms_finishes_a_committed_batch_and_reports_a_lease_lost_after_it() -> Result<()> {
    with_bound_steps(|fixture| {
        // The oldest 500 are one batch: the seeded message, which has the file, and 499 of these.
        fixture.admin.batch_execute(
            "INSERT INTO comms_messages (id, channel_id, direction, content, created_at)
             SELECT gen_random_uuid(), '27285000-0000-4000-8000-000000000006', 'inbound',
                    'synthetic', now() - interval '35 days'
               FROM generate_series(1, 500);
             CREATE FUNCTION public.announce_batch() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN PERFORM pg_notify('batch_committed', ''); RETURN NULL; END $$;
             CREATE TRIGGER announce_batch AFTER DELETE ON comms_messages
               FOR EACH STATEMENT EXECUTE FUNCTION public.announce_batch();
             LISTEN batch_committed;",
        )?;
        let (release, held) = std::sync::mpsc::channel::<()>();
        let blocker = fixture.runtime.spawn_blocking(move || held.recv());
        let run = fixture.runtime.spawn(fixture.begin(COMMS)?);
        // PostgreSQL delivers the notification only once the DELETE has committed.
        fixture
            .admin
            .notifications()
            .timeout_iter(Duration::from_secs(60))
            .next()?
            .context("the first batch commits")?;
        let files_at_loss = std::fs::read_dir(&fixture.storage)?.count();
        fixture.pool.revoke_fence();
        release.send(())?;
        let outcome = fixture.runtime.block_on(run)?;
        fixture.runtime.block_on(blocker)??;
        let lost = fixture.observe(COMMS, outcome)?;
        fixture.pool.rebind_fence(WriteFence::new(TOKEN, 1));
        let control = fixture.run(COMMS)?;

        assert_eq!(files_at_loss, 1, "the lease is lost before the unlink");
        assert_eq!(
            [lost, control],
            [
                Observed {
                    step: COMMS,
                    rows: 1,
                    files: 0,
                    ok: false,
                    error: Some(LOST.to_owned()),
                },
                Observed {
                    step: COMMS,
                    rows: 0,
                    files: 0,
                    ok: true,
                    error: None,
                },
            ]
        );
        Ok(())
    })
}
