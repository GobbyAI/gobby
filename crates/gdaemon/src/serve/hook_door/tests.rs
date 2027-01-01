use std::fs::{self, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use gobby_agents::host::WakeEffect;
use gobby_agents::messaging::wake::WebChatWake;
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::family::lifecycle::{ActivationEntry, SpawnKind};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::Ledger;
use gobby_core::periodic::{AttemptContext, NativeOutcome, NativeStop};
use gobby_core::postgres_pool::{FenceCapture, Pool, PoolSettings, TransactionError};
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRegistry, RecoverySlot, Registration, StepInput, StepOutput,
    StepTiming,
};
use gobby_core::write_fence::WriteFence;
use gobby_ingress::SessionAdmission;
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterOutcome};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::*;
use crate::front_door::hook_execution::lanes::HoldAdmission;
use crate::front_door::hook_execution::replay::InboxReplay;
use crate::front_door::hook_runtime::hold_open::{Hook, Interaction};
use crate::front_door::hook_runtime::hook_extensions::{
    hook_extensions, hook_extensions_for_backend,
};
use crate::front_door::worker_admission::{AdmissionState, AdmissionWriter, admit};
use crate::hold_open_interactions::startup::WebChatStart;
use crate::hold_open_interactions::{ConversationLookup, HoldAuthorityUnavailable};
use crate::hook_handlers::test_support::with_hook_database;
use crate::hook_inbox_drain::periodic::trace_pass;
use crate::hook_inbox_drain::{BARRIER_BUDGET, BARRIER_HARD_LIMIT, DispatchOutcome, ReplayBinding};
use crate::periodic::natives::{NATIVE_STEPS, NativeContext};
use crate::periodic::registry::{BoundStep, Registry};

mod archived_calls;
mod classification;
mod comms_handles;
mod production_corpus;
mod replay;
mod run_first_hook;

tokio::task_local! {
    pub(super) static OBSERVED_AUDIT_BOUND: std::cell::Cell<Option<Duration>>;
}

async fn inbox_registration_fixture(
    inputs: HookExtensionInputs,
    backend: RouteBackend,
) -> (
    ServedDoor,
    RecoveryRegistry,
    Option<Arc<HubInboxDrain>>,
    ContextParts,
) {
    inbox_registration_with_extensions(inputs, backend, Extensions::default()).await
}

async fn inbox_registration_with_extensions(
    inputs: HookExtensionInputs,
    backend: RouteBackend,
    mut extensions: Extensions,
) -> (
    ServedDoor,
    RecoveryRegistry,
    Option<Arc<HubInboxDrain>>,
    ContextParts,
) {
    let home = inputs.home.clone();
    let pool = Arc::clone(&inputs.pool);
    let door = hook_extensions_for_backend(inputs, &mut extensions, None, backend).await;
    let ctx = FamilyContext::unconfigured();
    let registry = RecoveryRegistry::default();
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut parts = ContextParts {
        publisher: ctx.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&pool)),
        config,
        home,
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    };
    parts.extensions.insert(registry.clone());
    let recovery_pool = crate::native_pools::ActiveLeasePool::default();
    recovery_pool.publish(Some(pool));
    parts.extensions.insert(recovery_pool);
    let mut lane_drain = None;
    let served = bind_drain_consumers(&ctx, &mut parts, door, |_, _, drain| {
        lane_drain = drain;
    });
    (served, registry, lane_drain, parts)
}

#[tokio::test]
async fn native_hook_door_registers_its_shared_recovery_drain() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (served, registry, lane, parts) =
        inbox_registration_fixture(test_inputs(home.path()), RouteBackend::Native).await;
    let registrations = registry.freeze();
    let registration = registrations
        .iter()
        .find(|entry| entry.slot == RecoverySlot::HookInboxDrain)
        .context("the native hook door must register its recovery drain")?;
    ensure!(registration.family == "hooks");
    ensure!(registration.timing == StepTiming::EveryStart);
    let lane = lane.context("the hook lane must receive the shared native drain")?;
    let periodic = parts
        .extensions
        .get::<HubInboxDrain>()
        .context("the periodic constructors must receive the shared native drain")?;
    ensure!(std::ptr::eq(periodic.as_ref(), lane.as_ref()));
    let recovery: Arc<dyn NativeRecoveryStep> = lane;
    ensure!(Arc::ptr_eq(&recovery, &registration.step));
    let classification = registrations
        .iter()
        .find(|entry| entry.slot == RecoverySlot::HookBarrierClassification)
        .context("the native hook door must register its barrier classification")?;
    ensure!(classification.family == "hooks");
    ensure!(classification.timing == StepTiming::EveryStart);
    shutdown(Some(served)).await;
    Ok(())
}

#[cfg(unix)]
#[test]
fn native_hook_door_uses_the_configured_live_ack_wait_budget() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let inbox = home.path().join("hooks/inbox");
        fs::create_dir_all(&inbox)?;
        let mut inputs = test_inputs_on(home.path(), pool);
        fs::write(home.path().join("machine_id"), inputs.hub.to_string())?;
        let mut epoch = ConfigEpoch::unpublished();
        Arc::make_mut(&mut epoch.active_values).insert(
            "hooks.hook_inbox_barrier_budget_seconds".into(),
            json!(0.05),
        );
        let (_publisher, config) = config_channel(epoch);
        inputs.observer.config = config;
        let (served, _, lane, _) = inbox_registration_fixture(inputs, RouteBackend::Native).await;
        let drain = lane.context("the hook lane must receive the shared native drain")?;
        let ctx = FamilyContext::unconfigured();
        drain
            .run(
                &ctx,
                StepInput {
                    spawn: SpawnKind::FirstStart,
                    restart_horizon_ms: 0,
                    drain: None,
                    outcome: None,
                    barrier: None,
                    barrier_complete: None,
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("inbox recovery failed: {error:?}"))?;

        let lock =
            crate::hook_spool::prepare_drain(&inbox)?.context("acquire the fixture drain lock")?;
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            drain.settle_acks(crate::hook_inbox_drain::AckWait::Live),
        )
        .await;
        assert!(started.elapsed() >= Duration::from_millis(50));
        drop(lock);
        shutdown(Some(served)).await;
        assert_eq!(
            result
                .context("the configured 50ms budget expires before the 2s guard")?
                .map_err(|error| anyhow::anyhow!("inbox acknowledgement failed: {error:?}"))?,
            0
        );
        Ok(())
    })
}

#[tokio::test]
async fn native_shutdown_uses_the_inner_audit_timeout_plus_margin() -> Result<()> {
    use crate::front_door::hook_runtime::allow_audit::AllowAuditSettings;

    let rows = [
        (None, None, 2, 5),
        (Some(8.0), None, 8, 11),
        (Some(8.0), Some(1), 8, 9),
    ];
    let mut observed = Vec::new();
    for (inner, margin, expected_inner, _) in rows {
        let home = tempfile::tempdir()?;
        let mut inputs = test_inputs(home.path());
        let mut epoch = ConfigEpoch::unpublished();
        let values = Arc::make_mut(&mut epoch.active_values);
        if let Some(inner) = inner {
            values.insert(
                "logging.allow_audit_shutdown_timeout_seconds".into(),
                json!(inner),
            );
        }
        if let Some(margin) = margin {
            values.insert(
                "logging.allow_audit_drain_margin_seconds".into(),
                json!(margin),
            );
        }
        assert_eq!(
            AllowAuditSettings::from_values(values).shutdown_timeout,
            Duration::from_secs(expected_inner)
        );
        let (_publisher, config) = config_channel(epoch);
        inputs.observer.config = config;
        let (served, _, lane, _) = inbox_registration_fixture(inputs, RouteBackend::Native).await;
        assert!(
            lane.is_some(),
            "a valid stored audit timeout keeps the native door available"
        );
        let bound = OBSERVED_AUDIT_BOUND
            .scope(std::cell::Cell::new(None), async {
                shutdown(Some(served)).await;
                OBSERVED_AUDIT_BOUND.with(std::cell::Cell::get)
            })
            .await;
        observed.push(bound);
    }
    assert_eq!(
        observed,
        rows.map(|(_, _, _, outer)| Some(Duration::from_secs(outer)))
    );
    Ok(())
}

#[tokio::test]
async fn stored_hook_inbox_order_violation_does_not_register_the_native_drain() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut inputs = test_inputs(home.path());
    let mut epoch = ConfigEpoch::unpublished();
    Arc::make_mut(&mut epoch.active_values)
        .insert("hooks.hook_inbox_barrier_poll_ms".into(), json!(6000));
    let (_publisher, config) = config_channel(epoch);
    inputs.observer.config = config;
    let (served, registry, lane, _) =
        inbox_registration_fixture(inputs, RouteBackend::Native).await;
    assert!(lane.is_none());
    assert!(registry.freeze().is_empty());
    shutdown(Some(served)).await;
    Ok(())
}

#[tokio::test]
async fn proxy_hook_door_leaves_recovery_inbox_unregistered() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (served, registry, lane, parts) =
        inbox_registration_fixture(test_inputs(home.path()), RouteBackend::Proxy).await;
    ensure!(registry.freeze().is_empty());
    ensure!(lane.is_none());
    ensure!(parts.extensions.get::<HubInboxDrain>().is_none());
    shutdown(Some(served)).await;
    Ok(())
}

#[tokio::test]
async fn invalid_stored_barrier_leaves_proxy_hook_startup_available() -> Result<()> {
    use crate::front_door::hook_execution::RulePass;

    let home = tempfile::tempdir()?;
    let mut inputs = test_inputs(home.path());
    let mut epoch = ConfigEpoch::unpublished();
    Arc::make_mut(&mut epoch.active_values)
        .insert(gobby_core::config::hook_inbox::POLL_KEY.into(), json!(6000));
    let (_publisher, config) = config_channel(epoch);
    inputs.observer.config = config;
    let (served, registry, lane, parts) =
        inbox_registration_fixture(inputs, RouteBackend::Proxy).await;
    assert!(parts.extensions.get::<RulePass>().is_some());
    assert!(registry.freeze().is_empty() && lane.is_none());
    let context = FamilyContext::new(parts);
    served
        .door
        .as_ref()
        .context("proxy hook door")?
        .bind(&context);
    shutdown(Some(served)).await;
    Ok(())
}

const DRAIN: &str = "hook-inbox-drain";
const PRUNE: &str = "hook-inbox-prune";
const QUARANTINE: &str = "hook-quarantine-retention";
const DEPLOYMENT: &str = "hook-inbox-periodic-fixture";
const HOUR: Duration = Duration::from_secs(3_600);
const EXPIRED_MARKER: &str = "expired-inbox-fixture-marker";

struct PeriodicInboxFixture {
    served: ServedDoor,
    family: FamilyContext,
    registry: Registry,
    recovery: Vec<Registration>,
    inbox: PathBuf,
    hub: Uuid,
}

impl PeriodicInboxFixture {
    async fn new(home: &Path, pool: Arc<Pool>) -> Result<Self> {
        Self::new_for_group(home, pool, DRAIN).await
    }

    /// For rows that replay hooks: a replay has three times its default limit. On a busy machine
    /// one that nothing holds up took 4 s and more, and was cut at the default of 5 s.
    async fn new_for_replays(home: &Path, pool: Arc<Pool>) -> Result<Self> {
        let mut epoch = ConfigEpoch::unpublished();
        Arc::make_mut(&mut epoch.active_values)
            .insert("hooks.hook_inbox_barrier_budget_seconds".into(), json!(15));
        Self::configured(home, pool, DRAIN, epoch).await
    }

    async fn new_for_group(home: &Path, pool: Arc<Pool>, group: &str) -> Result<Self> {
        Self::configured(home, pool, group, ConfigEpoch::unpublished()).await
    }

    async fn configured(
        home: &Path,
        pool: Arc<Pool>,
        group: &str,
        epoch: ConfigEpoch,
    ) -> Result<Self> {
        let fence = WriteFence::new(DEPLOYMENT, 1);
        pool.transaction::<_, TransactionError, _>(None, async |tx| {
            tx.execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&DEPLOYMENT],
            )
            .await?;
            Ok(())
        })
        .await?;
        pool.rebind_fence(fence.clone());
        let mut inputs = test_inputs_on(home, pool);
        let (_publisher, config) = config_channel(epoch);
        inputs.observer.config = config;
        let hub = inputs.hub;
        fs::write(home.join("machine_id"), hub.to_string())?;
        let inbox = home.join("hooks/inbox");
        fs::create_dir_all(&inbox)?;
        let (served, recovery, lane_drain, parts) =
            inbox_registration_fixture(inputs, RouteBackend::Native).await;
        let family = inbox_family_with_lanes(parts, hub, lane_drain)?;
        served
            .door
            .as_ref()
            .context("the hook door was built")?
            .bind(&family);
        let groups = crate::periodic::steps::groups()
            .into_iter()
            .filter(|row| row.group == group)
            .collect();
        let registry = Registry::new(groups);
        let native_families = ["hooks"].into_iter().collect();
        let context = NativeContext {
            database_url: "",
            home,
            fence: Some(&fence),
            family: Some(&family),
            native_families: Some(&native_families),
            clock: None,
        };
        let members = NATIVE_STEPS
            .iter()
            .filter(|entry| entry.group == group)
            .map(|entry| (entry.construct)(&context).map(|bound| (entry.step, bound)))
            .collect::<std::io::Result<Vec<_>>>()?;
        if group == DRAIN {
            if members.len() == 2 {
                ensure!(registry.bind_cohort(DRAIN, members));
            }
        } else if let [(step, bound)] = members.as_slice() {
            ensure!(registry.bind_native(step, Arc::clone(bound)).is_ok());
        }
        Ok(Self {
            served,
            family,
            registry,
            recovery: recovery.freeze(),
            inbox,
            hub,
        })
    }

    fn recovery(&self) -> Result<&Registration> {
        self.recovery
            .iter()
            .find(|entry| entry.slot == RecoverySlot::HookInboxDrain)
            .context("the native hook door must register its recovery drain")
    }

    fn steps(&self) -> Result<(BoundStep, BoundStep)> {
        Ok((
            self.registry
                .native(DRAIN)
                .context("the native periodic inbox drain must bind")?,
            self.registry
                .native(PRUNE)
                .context("the native periodic inbox prune must bind")?,
        ))
    }

    async fn old_files(&self, anchor: SystemTime) -> Result<PathBuf> {
        Ledger::new(self.inbox.clone())
            .mark_processed(EXPIRED_MARKER, None, Some("Notification"))
            .await?;
        let temp = self.inbox.join("old-inbox-fixture.tmp");
        put_temp(&temp, anchor - HOUR - Duration::from_secs(1))?;
        Ok(temp)
    }

    fn put_envelope(&self, id: &str) -> Result<PathBuf> {
        let path = self.inbox.join(format!("{id}.json"));
        fs::write(&path, serde_json::to_vec(&self.envelope())?)?;
        Ok(path)
    }

    fn envelope(&self) -> Value {
        json!({
            "schema_version": 1,
            "enqueued_at": "2026-11-28T00:00:00Z",
            "critical": false,
            "response_capability": "hook-response.v1",
            "hook_type": "Notification",
            "source": "claude",
            "input_data": {"machine_id": self.hub, "message": "native inbox fixture"},
            "headers": {},
        })
    }

    fn adapter(&self, pool: Arc<Pool>) -> InboxReplay {
        InboxReplay::new(
            pool,
            Arc::new(SessionAdmission::default()),
            self.inbox.clone(),
            Arc::default(),
            BARRIER_BUDGET,
        )
    }

    fn binding(&self) -> ReplayBinding {
        ReplayBinding {
            hub_machine: self.hub,
            session: None,
        }
    }

    async fn shutdown(self) {
        shutdown(Some(self.served)).await;
    }
}

fn put_temp(path: &Path, modified: SystemTime) -> Result<()> {
    fs::File::create_new(path)?.set_times(FileTimes::new().set_modified(modified))?;
    Ok(())
}

fn retention_anchor() -> Result<SystemTime> {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
    Ok(SystemTime::UNIX_EPOCH + Duration::from_secs(now.as_secs()) + HOUR * 48)
}

async fn run_inbox_step(step: &BoundStep, anchor: SystemTime, stopped: bool) -> NativeOutcome {
    let (_send, stop) = watch::channel(stopped);
    step.run(
        NativeStop(stop),
        Some(&AttemptContext {
            epoch: ConfigEpoch::unpublished(),
            utc_anchor: anchor,
        }),
        None,
    )
    .await
}

fn inbox_step_ok(outcome: NativeOutcome) -> Result<()> {
    ensure!(outcome.ok, "native inbox step failed: {outcome:?}");
    Ok(())
}

fn inbox_dispatch_count(trace: &str, envelope: &str, phase: &str) -> usize {
    trace
        .lines()
        .filter(|line| {
            line.contains("hook_inbox_dispatch_settled")
                && line.contains(envelope)
                && line.contains(&format!("phase={phase}"))
        })
        .count()
}

#[test]
fn native_inbox_barrier_then_periodic_dispatches_each_envelope_once() -> Result<()> {
    let log_home = tempfile::tempdir()?;
    let log = log_home.path().join("fixture-hooks.log");
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Mutex::new(fs::File::create_new(&log)?))
        .finish();
    let _trace = tracing::subscriber::set_default(subscriber);
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture = PeriodicInboxFixture::new(home.path(), pool).await?;
        let recovery = fixture.recovery()?;
        let (drain, _) = fixture.steps()?;
        let horizon_ms = 1_800_000_000_000_i64;
        let before = "n-1799999999999-before-bind";
        let after = "n-1800000000001-after-bind";
        let before_path = fixture.put_envelope(before)?;
        let (writer, admission) = AdmissionWriter::new();
        writer.reset(2);
        writer.bound(2);
        let headers = axum::http::HeaderMap::new();
        let refused = admit(
            Some(&admission),
            &axum::http::Method::POST,
            "/api/hooks/execute",
            &headers,
        );
        ensure!(matches!(refused, Err(snapshot) if snapshot.state == AdmissionState::Pending));
        let after_path = fixture.put_envelope(after)?;
        let output = recovery
            .step
            .run(
                &fixture.family,
                StepInput {
                    spawn: SpawnKind::Respawn,
                    restart_horizon_ms: horizon_ms,
                    drain: None,
                    outcome: None,
                    barrier: None,
                    barrier_complete: None,
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("inbox recovery failed: {error:?}"))?;
        ensure!(
            matches!(&output, StepOutput::Drain(fields) if fields.replayed == 1),
            "expected recovery to replay one envelope, got {output:?}"
        );
        let ledger = Ledger::new(fixture.inbox.clone());
        ensure!(!before_path.exists() && ledger.is_processed(before).await?);
        ensure!(after_path.exists() && !ledger.is_processed(after).await?);
        let pending_trace = fs::read_to_string(&log)?;
        ensure!(inbox_dispatch_count(&pending_trace, before, "recovery") == 1);
        ensure!(
            !pending_trace
                .lines()
                .any(|line| line.contains("hook_inbox_dispatch_settled") && line.contains(after))
        );

        writer.carry_set(2, true, None);
        ensure!(writer.slot_ok(2, RecoverySlot::WakeReplayOpen));
        ensure!(writer.worker_serving(2));
        ensure!(admission.is_open());
        let anchor = SystemTime::UNIX_EPOCH + Duration::from_millis(1_800_000_000_101);
        inbox_step_ok(run_inbox_step(&drain, anchor, false).await)?;
        ensure!(
            after_path.exists(),
            "a fresh post-bind envelope stays queued"
        );
        let aged = anchor + Duration::from_secs(120);
        inbox_step_ok(run_inbox_step(&drain, aged, false).await)?;
        ensure!(!after_path.exists() && ledger.is_processed(after).await?);
        let opened_trace = fs::read_to_string(&log)?;
        ensure!(inbox_dispatch_count(&opened_trace, after, "periodic") == 1);
        let duplicate = fixture.put_envelope(after)?;
        inbox_step_ok(run_inbox_step(&drain, aged + Duration::from_secs(60), false).await)?;
        ensure!(
            !duplicate.exists(),
            "the answered duplicate is removed without dispatch"
        );
        let final_trace = fs::read_to_string(&log)?;
        let latest = final_trace
            .strip_prefix(&opened_trace)
            .context("the log preserves earlier events")?;
        ensure!(
            latest
                .lines()
                .any(|line| line.contains("hook_inbox_periodic_pass_completed")
                    && line.contains("wins=0"))
        );
        ensure!(inbox_dispatch_count(&final_trace, before, "recovery") == 1);
        ensure!(inbox_dispatch_count(&final_trace, after, "periodic") == 1);
        ensure!(!latest.contains("hook_inbox_dispatch_settled"));
        fixture.shutdown().await;
        Ok(())
    })
}

#[test]
fn first_attempt_and_hourly_prune_follow_the_worker_cadence() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture = PeriodicInboxFixture::new(home.path(), pool).await?;
        let (drain, prune) = fixture.steps()?;
        let anchor = retention_anchor()?;
        let temp = fixture.old_files(anchor).await?;

        let machine = home.path().join("machine_id");
        fs::remove_file(&machine)?;
        ensure!(
            !run_inbox_step(&drain, anchor, false).await.ok,
            "the first drain must fail without machine identity"
        );
        fs::write(&machine, fixture.hub.to_string())?;
        inbox_step_ok(run_inbox_step(&drain, anchor, false).await)?;
        inbox_step_ok(run_inbox_step(&prune, anchor, false).await)?;
        ensure!(
            !temp.exists(),
            "the next successful drain allows the first due prune"
        );

        put_temp(&temp, anchor - HOUR - Duration::from_secs(1))?;
        inbox_step_ok(run_inbox_step(&drain, anchor, false).await)?;
        inbox_step_ok(run_inbox_step(&prune, anchor, false).await)?;
        ensure!(temp.exists(), "the prune deadline is hourly");
        tokio::time::pause();
        tokio::time::advance(HOUR).await;
        tokio::time::resume();
        inbox_step_ok(run_inbox_step(&drain, anchor + HOUR, false).await)?;
        inbox_step_ok(run_inbox_step(&prune, anchor + HOUR, false).await)?;
        ensure!(!temp.exists(), "the following hourly prune ran");
        fixture.shutdown().await;
        Ok(())
    })
}

#[test]
fn periodic_maintenance_preserves_fresh_and_claimed_entries() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture = PeriodicInboxFixture::new(home.path(), pool).await?;
        let (drain, prune) = fixture.steps()?;
        let anchor = retention_anchor()?;
        let temp = fixture.old_files(anchor).await?;
        let cutoff = fixture.inbox.join("inbox-cutoff.tmp");
        let claimed = fixture.inbox.join("inbox-fixture.claimed.tmp");
        put_temp(&cutoff, anchor - HOUR)?;
        inbox_step_ok(run_inbox_step(&drain, anchor, false).await)?;
        inbox_step_ok(run_inbox_step(&prune, anchor, false).await)?;
        ensure!(temp.exists(), "the first pass skips prune");
        inbox_step_ok(run_inbox_step(&drain, anchor, false).await)?;
        put_temp(&claimed, anchor - HOUR * 2)?;
        inbox_step_ok(run_inbox_step(&prune, anchor, false).await)?;
        ensure!(!temp.exists());
        ensure!(
            cutoff.exists(),
            "an exact one-hour temp survives the strict cutoff"
        );
        ensure!(claimed.exists(), "a receipt claim survives a due prune");
        ensure!(
            Ledger::new(fixture.inbox.clone())
                .marker(EXPIRED_MARKER)
                .await?
                .is_none()
        );
        fixture.shutdown().await;
        Ok(())
    })
}

#[test]
fn revoked_inbox_maintenance_preserves_expired_files() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture = PeriodicInboxFixture::new(home.path(), Arc::clone(&pool)).await?;
        let (drain, prune) = fixture.steps()?;
        let log = home.path().join("stopped-drain.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(Mutex::new(fs::File::create_new(&log)?))
            .finish();
        let _trace = tracing::subscriber::set_default(subscriber);
        let anchor = retention_anchor()?;
        let temp = fixture.old_files(anchor).await?;
        inbox_step_ok(run_inbox_step(&drain, anchor, false).await)?;
        inbox_step_ok(run_inbox_step(&drain, anchor, false).await)?;

        ensure!(
            read_inbox_fence(&pool).await,
            "the current fence admits reads"
        );
        let completed = |trace: &str| {
            trace
                .lines()
                .filter(|line| line.contains("hook_inbox_periodic_pass_completed"))
                .count()
        };
        let completed_before = completed(&fs::read_to_string(&log)?);
        ensure!(completed_before > 0, "the trace observes an admitted pass");
        let stranded = fixture
            .inbox
            .join("n-1800000000000-stopped.json.test.claimed.tmp");
        put_temp(&stranded, anchor - HOUR * 2)?;
        ensure!(!run_inbox_step(&drain, anchor, true).await.ok);
        ensure!(
            stranded.exists(),
            "a stopped drain does not restore the claim"
        );
        ensure!(
            completed(&fs::read_to_string(&log)?) == completed_before,
            "a stopped drain does not report a completed scan"
        );

        pool.revoke_fence();
        let refused = run_inbox_step(&prune, anchor, false).await;
        ensure!(
            !refused.ok,
            "revoked prune must refuse before mutating the spool"
        );
        ensure!(temp.exists(), "expired temp survives the revoked prune");
        ensure!(
            Ledger::new(fixture.inbox.clone())
                .marker(EXPIRED_MARKER)
                .await?
                .is_some()
        );
        fixture.shutdown().await;
        Ok(())
    })
}

async fn read_inbox_fence(pool: &Pool) -> bool {
    pool.transaction::<_, TransactionError, _>(None, async |tx| {
        tx.query_one("SELECT 1", &[]).await?;
        Ok(())
    })
    .await
    .is_ok()
}

async fn fixture_epoch(pool: &Pool, epoch: i64) -> Result<()> {
    update_fixture_epoch(pool, epoch).await?;
    pool.rebind_fence(WriteFence::new(DEPLOYMENT, epoch));
    Ok(())
}

async fn update_fixture_epoch(pool: &Pool, epoch: i64) -> Result<()> {
    pool.transaction::<_, TransactionError, _>(None, async |tx| {
        tx.execute(
            "UPDATE deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2",
            &[&epoch, &DEPLOYMENT],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

fn quarantine_anchor() -> Result<SystemTime> {
    Ok(chrono::DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z")?.into())
}

fn write_quarantine_file(path: &Path, value: &Value, modified: SystemTime) -> Result<()> {
    let file = fs::File::create_new(path)?;
    serde_json::to_writer(&file, value)?;
    file.set_times(FileTimes::new().set_modified(modified))?;
    Ok(())
}

fn quarantine_pair(
    dir: &Path,
    name: &str,
    timestamp: &str,
    payload_mtime: SystemTime,
    sidecar_mtime: SystemTime,
) -> Result<[PathBuf; 2]> {
    let payload = dir.join(format!("{name}.json"));
    let sidecar = dir.join(format!("{name}.json.meta.json"));
    write_quarantine_file(&payload, &json!({}), payload_mtime)?;
    write_quarantine_file(
        &sidecar,
        &json!({"quarantined_at": timestamp}),
        sidecar_mtime,
    )?;
    Ok([payload, sidecar])
}

fn expired_quarantine_pair(dir: &Path, name: &str, anchor: SystemTime) -> Result<[PathBuf; 2]> {
    quarantine_pair(dir, name, "2026-01-30T23:59:59Z", anchor, anchor)
}

#[test]
fn native_quarantine_prunes_only_expired_entries_in_its_spool() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture = PeriodicInboxFixture::new_for_group(home.path(), pool, QUARANTINE).await?;
        let quarantine = fixture.inbox.join("quarantine");
        fs::create_dir(&quarantine)?;
        let anchor = quarantine_anchor()?;
        let cutoff = anchor - Duration::from_secs(86_400);
        let old = cutoff - Duration::from_secs(1);
        let expired = expired_quarantine_pair(&quarantine, "expired-timestamp", anchor)?;
        let boundary = quarantine_pair(&quarantine, "cutoff", "2026-01-31T00:00:00Z", old, old)?;
        let fresh = quarantine_pair(&quarantine, "fresh", "2026-01-31T00:00:01Z", old, old)?;
        let expired_payload = quarantine_pair(&quarantine, "expired-payload", "bad", old, anchor)?;
        let fresh_payload = quarantine_pair(&quarantine, "fresh-payload", "bad", anchor, old)?;
        let orphan_sidecar = quarantine.join("orphan-sidecar.json.meta.json");
        let orphan_payload = quarantine.join("orphan-payload.json");
        write_quarantine_file(&orphan_sidecar, &json!({"quarantined_at": "bad"}), old)?;
        write_quarantine_file(&orphan_payload, &json!({}), old)?;
        let outside = expired_quarantine_pair(&fixture.inbox, "outside", anchor)?;
        let claimed = fixture
            .inbox
            .join("n-1800000000000-held.json.test.claimed.tmp");
        put_temp(&claimed, old)?;

        let step = fixture
            .registry
            .native(QUARANTINE)
            .context("native hook quarantine retention must bind")?;
        inbox_step_ok(run_inbox_step(&step, anchor, false).await)?;
        for path in expired
            .into_iter()
            .chain(expired_payload)
            .chain([orphan_sidecar, orphan_payload])
        {
            ensure!(
                !path.exists(),
                "expired quarantine entry survives: {}",
                path.display()
            );
        }
        for path in boundary
            .into_iter()
            .chain(fresh)
            .chain(fresh_payload)
            .chain(outside)
            .chain([claimed])
        {
            ensure!(
                path.is_file(),
                "quarantine changed a retained entry: {}",
                path.display()
            );
        }
        fixture.shutdown().await;
        Ok(())
    })
}

#[test]
fn revoked_quarantine_attempt_preserves_expired_pair() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture =
            PeriodicInboxFixture::new_for_group(home.path(), Arc::clone(&pool), QUARANTINE).await?;
        let quarantine = fixture.inbox.join("quarantine");
        fs::create_dir(&quarantine)?;
        let anchor = quarantine_anchor()?;
        let live = expired_quarantine_pair(&quarantine, "live", anchor)?;
        ensure!(
            read_inbox_fence(&pool).await,
            "the current DB fence permits the pass"
        );
        let step = fixture
            .registry
            .native(QUARANTINE)
            .context("native hook quarantine retention must bind")?;
        inbox_step_ok(run_inbox_step(&step, anchor, false).await)?;
        ensure!(live.iter().all(|path| !path.exists()));

        let stopped = expired_quarantine_pair(&quarantine, "stopped", anchor)?;
        ensure!(
            !run_inbox_step(&step, anchor, true).await.ok,
            "stop must refuse the pass"
        );
        ensure!(stopped.iter().all(|path| path.is_file()));

        let superseded = expired_quarantine_pair(&quarantine, "superseded", anchor)?;
        update_fixture_epoch(&pool, 2).await?;
        ensure!(
            pool.capture_fence_for(&WriteFence::new(DEPLOYMENT, 1))
                .is_some()
        );
        ensure!(
            !read_inbox_fence(&pool).await,
            "the old fence cannot read after DB supersession"
        );
        ensure!(
            !run_inbox_step(&step, anchor, false).await.ok,
            "DB supersession must refuse the pass"
        );
        ensure!(superseded.iter().chain(&stopped).all(|path| path.is_file()));
        fixture.shutdown().await;
        Ok(())
    })?;

    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture =
            PeriodicInboxFixture::new_for_group(home.path(), Arc::clone(&pool), QUARANTINE).await?;
        let quarantine = fixture.inbox.join("quarantine");
        fs::create_dir(&quarantine)?;
        let anchor = quarantine_anchor()?;
        let expired = expired_quarantine_pair(&quarantine, "locally-revoked", anchor)?;
        let step = fixture
            .registry
            .native(QUARANTINE)
            .context("native hook quarantine retention must bind")?;
        ensure!(read_inbox_fence(&pool).await);
        pool.revoke_fence();
        ensure!(
            !run_inbox_step(&step, anchor, false).await.ok,
            "local revoke must refuse the pass"
        );
        ensure!(expired.iter().all(|path| path.is_file()));
        fixture.shutdown().await;
        Ok(())
    })
}

async fn observe_replay_capture(
    fixture: &PeriodicInboxFixture,
    pool: Arc<Pool>,
    envelope_id: &str,
) -> Result<(bool, bool, bool)> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let adapter = fixture.adapter(Arc::clone(&pool));
    let envelope = fixture.envelope();
    adapter
        .replay_with(envelope_id, &envelope, fixture.binding(), move |_, _| {
            Box::pin(async move {
                let admitted = read_inbox_fence(&pool).await;
                let _ = send.send((
                    admitted,
                    FenceCapture::current_refused(),
                    FenceCapture::current_for(&pool).is_some(),
                ));
                Err(AdapterExecutionError::DaemonNotReady {
                    reason: "fixture completed its read-only probe".to_owned(),
                })
            })
        })
        .await;
    receive
        .await
        .context("the replay adapter must reach its read-only fence probe")
}

#[test]
fn replay_keeps_an_original_same_pool_capture() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture = PeriodicInboxFixture::new(home.path(), Arc::clone(&pool)).await?;
        let capture = pool.capture_fence();
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        ensure!(
            !read_inbox_fence(&pool).await,
            "a fresh capture would observe the non-authoritative epoch"
        );
        let observed = capture
            .scope(observe_replay_capture(
                &fixture,
                pool,
                "n-1800000000000-same-pool",
            ))
            .await?;
        ensure!(
            observed.0,
            "bound replay must keep the authoritative original same-pool epoch"
        );
        ensure!(!observed.1, "the read-only probe had no authority refusal");
        ensure!(observed.2, "the probe keeps the exact pool's capture");
        fixture.shutdown().await;
        Ok(())
    })
}

#[test]
fn stale_replay_capture_does_not_acquire_the_replacement_epoch() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let fixture = PeriodicInboxFixture::new(home.path(), Arc::clone(&pool)).await?;
        let capture = pool.capture_fence();
        fixture_epoch(&pool, 2).await?;
        let scoped = capture
            .scope(observe_replay_capture(
                &fixture,
                Arc::clone(&pool),
                "n-1800000000000-old-scope",
            ))
            .await?;
        ensure!(
            !scoped.0,
            "a stale bound replay capture must refuse the read-only preflight"
        );
        ensure!(scoped.1, "the original authority reports the refusal");
        ensure!(scoped.2, "the stale probe keeps the exact pool's capture");
        let direct =
            observe_replay_capture(&fixture, Arc::clone(&pool), "n-1800000000000-uncaptured")
                .await?;
        ensure!(
            direct == (true, false, true),
            "uncaptured replay uses the current pool fence"
        );
        let foreign = test_inputs(home.path()).pool.capture_fence();
        let fallback = foreign
            .scope(observe_replay_capture(
                &fixture,
                pool,
                "n-1800000000000-other-pool",
            ))
            .await?;
        ensure!(
            fallback == (true, false, true),
            "a different pool's capture is replaced by the replay pool's current fence"
        );
        fixture.shutdown().await;
        Ok(())
    })
}

#[test]
fn replay_already_answered_and_exception_paths_keep_settled_outcomes() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let log = home.path().join("replay-settlement.log");
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(Mutex::new(fs::File::create_new(&log)?))
            .finish();
        let _trace = tracing::subscriber::set_default(subscriber);
        let fixture = PeriodicInboxFixture::new(home.path(), Arc::clone(&pool)).await?;
        let adapter = fixture.adapter(pool);
        let envelope = fixture.envelope();
        let (first_send, first_receive) = tokio::sync::oneshot::channel();
        let id = "n-1800000000000-answered-control";
        let first = trace_pass(
            "periodic",
            adapter.replay_with(id, &envelope, fixture.binding(), move |_, _| {
                Box::pin(async move {
                    let _ = first_send.send(());
                    Ok(AdapterOutcome {
                        response: Default::default(),
                        evaluated: true,
                        credential: None,
                        hold: None,
                        notice: None,
                    })
                })
            }),
        )
        .await;
        ensure!(first == DispatchOutcome::Settled);
        first_receive
            .await
            .context("the first settlement invokes the adapter")?;
        let (repeat_send, repeat_receive) = tokio::sync::oneshot::channel();
        let repeat = trace_pass(
            "periodic",
            adapter.replay_with(id, &envelope, fixture.binding(), move |_, _| {
                Box::pin(async move {
                    let _ = repeat_send.send(());
                    Err(AdapterExecutionError::Failed {
                        message: "unexpected repeat adapter call".to_owned(),
                    })
                })
            }),
        )
        .await;
        ensure!(repeat == DispatchOutcome::Settled && repeat_receive.await.is_err());
        let exception_id = "n-1800000000000-exception-control";
        let exception = trace_pass(
            "periodic",
            adapter.replay_with(exception_id, &envelope, fixture.binding(), |_, _| {
                Box::pin(async {
                    Err(AdapterExecutionError::Failed {
                        message: "fixture adapter error".to_owned(),
                    })
                })
            }),
        )
        .await;
        ensure!(
            exception == DispatchOutcome::Settled,
            "the exception answer still settles"
        );
        let events = fs::read_to_string(&log)?;
        ensure!(inbox_dispatch_count(&events, id, "periodic") == 1);
        ensure!(inbox_dispatch_count(&events, exception_id, "periodic") == 0);
        fixture.shutdown().await;
        Ok(())
    })
}

/// Composition inputs over a lazy pool with no reachable database.
fn test_inputs(home: &Path) -> HookExtensionInputs {
    let pool = Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-hook-door-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool"),
    );
    test_inputs_on(home, pool)
}

fn test_inputs_on(home: &Path, pool: Arc<Pool>) -> HookExtensionInputs {
    let transcripts = TranscriptHost::new(Arc::clone(&pool), home.to_path_buf());
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let user_home = home.join("user-home");
    HookExtensionInputs {
        pool,
        hub: Uuid::from_u128(1),
        home: home.to_path_buf(),
        user_home: Some(user_home.clone()),
        environment: Vec::new(),
        observer: ObserverHost {
            user_home,
            archive_dir: transcripts.archive_root(None),
            transcript_permits: Arc::clone(transcripts.permits()),
            config,
            native_failures: Default::default(),
        },
        tools: NativeToolsSlot::default(),
        coordinator: Arc::new(SessionCoordinator::default()),
    }
}

async fn served(home: &Path) -> ServedDoor {
    let door = hook_extensions(test_inputs(home), &mut Extensions::default()).await;
    ServedDoor {
        door: Some(door),
        drain: None,
        processor: None,
        replay: None,
        holds: None,
        handoff_owner: None,
        waits: None,
        dropped: false,
    }
}

#[tokio::test]
async fn native_hook_door_builds_one_shared_drain() {
    let home = tempfile::tempdir().expect("a temporary home");
    let door = hook_extensions_for_backend(
        test_inputs(home.path()),
        &mut Extensions::default(),
        None,
        RouteBackend::Native,
    )
    .await;

    let ctx = FamilyContext::unconfigured();
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut parts = ContextParts {
        publisher: ctx.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: home.path().to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::default(),
    };
    let mut lane_drain = None;
    let served = bind_drain_consumers(&ctx, &mut parts, door, |_, _, drain| {
        lane_drain = drain;
    });
    let lifecycle_drain = served
        .door
        .as_ref()
        .and_then(HookDoor::inbox_drain)
        .expect("Native builds an inbox drain");
    let lane_drain = lane_drain.as_deref().expect("lane receives the drain");
    let shutdown_drain = served
        .drain
        .as_deref()
        .expect("shutdown receives the drain");
    assert!(std::ptr::eq(lifecycle_drain, lane_drain));
    assert!(std::ptr::eq(lifecycle_drain, shutdown_drain));
    shutdown(Some(served)).await;
}

#[tokio::test]
async fn proxy_hook_door_builds_no_drain() {
    let home = tempfile::tempdir().expect("a temporary home");
    let door = hook_extensions_for_backend(
        test_inputs(home.path()),
        &mut Extensions::default(),
        None,
        RouteBackend::Proxy,
    )
    .await;

    assert!(door.inbox_drain().is_none(), "Proxy has no inbox drain");
    door.shutdown(Duration::from_secs(5)).await;
}

/// Serve's context parts over `pool`, with an unpublished configuration.
fn serve_parts(home: &Path, pool: &Arc<Pool>, extensions: Extensions) -> ContextParts {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    ContextParts {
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
    }
}

#[tokio::test]
async fn native_chat_start_publishes_one_runtime_for_websocket_and_hold_lookup() -> Result<()> {
    let home = tempfile::tempdir()?;
    let inputs = test_inputs(home.path());
    let pool = Arc::clone(&inputs.pool);
    let machine = inputs.hub;
    fs::write(home.path().join("machine_id"), machine.to_string())?;
    let mut extensions = Extensions::default();
    extensions.insert(TranscriptHost::new(
        Arc::clone(&pool),
        home.path().to_owned(),
    ));
    extensions.insert(NativeToolsSlot::default());
    extensions.insert(gateway_slot::GatewaySlot::default());
    extensions.insert(BroadcastBroker::default());
    let parts = serve_parts(home.path(), &pool, extensions);
    let entries = [ActivationEntry {
        family: &gobby_chat::CHAT,
        backend: RouteBackend::Native,
    }];
    let parts = crate::serve::install_mcp_runtime(parts, &entries)
        .await
        .map_err(|failure| anyhow::anyhow!(failure.message))?;
    let ctx = FamilyContext::new(parts);
    let served = bind(&ctx).context("native hook door must be bound first")?;
    shutdown(Some(served)).await;
    ensure!(
        ctx.extension::<Arc<dyn LifecyclePort>>().is_some(),
        "the hook door must provide the lifecycle port"
    );
    let runtime = ctx
        .extension::<ChatRuntime>()
        .context("native chat startup must publish the WebSocket runtime")?;
    let lookup = ctx
        .extension::<Arc<dyn ConversationLookup>>()
        .context("held interactions must use the published runtime")?;
    let same_runtime: Arc<dyn ConversationLookup> = runtime;
    ensure!(Arc::ptr_eq(&same_runtime, lookup.as_ref()));
    Ok(())
}

/// Native chat starts before the pool has a lease, so start must succeed and the bound wake
/// must refuse by the fence. Without native chat the wake keeps answering that no chat is live.
#[tokio::test]
async fn only_a_native_chat_start_binds_the_web_chat_wake() -> Result<()> {
    for native in [false, true] {
        let home = tempfile::tempdir()?;
        let inputs = test_inputs(home.path());
        let pool = Arc::clone(&inputs.pool);
        fs::write(home.path().join("machine_id"), inputs.hub.to_string())?;
        let mut extensions = Extensions::default();
        extensions.insert(TranscriptHost::new(
            Arc::clone(&pool),
            home.path().to_owned(),
        ));
        extensions.insert(NativeToolsSlot::default());
        extensions.insert(gateway_slot::GatewaySlot::default());
        extensions.insert(BroadcastBroker::default());
        let parts = serve_parts(home.path(), &pool, extensions);
        let entries = [ActivationEntry {
            family: &gobby_chat::CHAT,
            backend: if native {
                RouteBackend::Native
            } else {
                RouteBackend::Proxy
            },
        }];
        let parts = crate::serve::install_mcp_runtime(parts, &entries)
            .await
            .map_err(|failure| anyhow::anyhow!(failure.message))?;
        let ctx = FamilyContext::new(parts);
        let served = bind(&ctx).context("the hook door must be bound first")?;
        let wake = ctx
            .extension::<FencedWebChatWake>()
            .context("startup must publish the one web chat wake")?;
        let effect = wake.wake_web_chat(Uuid::new_v4()).await;
        shutdown(Some(served)).await;
        if native {
            ensure!(
                matches!(effect, WakeEffect::Refused("write_fence_revoked")),
                "native chat start must bind the web chat wake"
            );
        } else {
            ensure!(
                matches!(effect, WakeEffect::Failed("no_live_web_chat_session")),
                "the web chat wake must stay unbound without native chat"
            );
        }
    }
    Ok(())
}

/// What the held interactions are composed from: the context with serve's broker and status
/// worker, and the parts with the recovery registry and the chat runtime's `lookup`.
fn hold_parts(
    home: &Path,
    pool: &Arc<Pool>,
    lookup: Option<Arc<dyn ConversationLookup>>,
) -> (FamilyContext, ContextParts, RecoveryRegistry) {
    hold_parts_with(home, pool, lookup, Extensions::default())
}

/// The same with what else serve published in `served`.
fn hold_parts_with(
    home: &Path,
    pool: &Arc<Pool>,
    lookup: Option<Arc<dyn ConversationLookup>>,
    mut served: Extensions,
) -> (FamilyContext, ContextParts, RecoveryRegistry) {
    served.insert(BroadcastBroker::default());
    served.insert(StatusWorker(Arc::new(|_, _| {})));
    let registry = RecoveryRegistry::default();
    let mut extensions = Extensions::default();
    extensions.insert(registry.clone());
    if let Some(lookup) = lookup {
        extensions.insert(lookup);
    }
    (
        FamilyContext::new(serve_parts(home, pool, served)),
        serve_parts(home, pool, extensions),
        registry,
    )
}

/// The production switch is off: nothing is composed, registered or published.
#[tokio::test]
async fn hold_open_interactions_stay_unbound_while_the_cut_is_off() -> Result<()> {
    let home = tempfile::tempdir()?;
    let pool = test_inputs(home.path()).pool;
    let lookup: Arc<dyn ConversationLookup> = Arc::new(ChatRuntime::default());
    let (ctx, mut parts, registry) = hold_parts(home.path(), &pool, Some(lookup));
    ensure!(interactions(&ctx, &mut parts).await.is_none());
    ensure!(parts.extensions.get::<WebChatStart>().is_none());
    ensure!(registry.freeze().is_empty());
    Ok(())
}

/// With the cut on, one start serves the recovery slot, the published extension and the hook
/// lane. Until its expiry has succeeded the lane refuses, so no tool runs unasked.
#[test]
fn hold_open_interactions_refuse_until_the_registered_start_succeeds() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;

        // Without a lookup nothing is registered, which fails the recovery slot.
        let (ctx, mut parts, registry) = hold_parts(home.path(), &pool, None);
        let lane = interactions_with(&ctx, &mut parts, true)
            .await
            .context("an active cut always binds the lane")?;
        refuses(lane.as_ref()).await?;
        ensure!(registry.freeze().is_empty());

        let lookup: Arc<dyn ConversationLookup> = Arc::new(ChatRuntime::default());
        let (ctx, mut parts, registry) = hold_parts(home.path(), &pool, Some(lookup));
        let lane = interactions_with(&ctx, &mut parts, true)
            .await
            .context("an active cut binds the lane")?;
        let start = parts
            .extensions
            .get::<WebChatStart>()
            .context("the start is published")?;
        let registrations = registry.freeze();
        let [registered] = registrations.as_slice() else {
            anyhow::bail!("the start is the one registered step");
        };
        ensure!(registered.slot == RecoverySlot::PendingInteractionExpire);

        refuses(lane.as_ref()).await?;
        rename_interactions(&pool, "pending_interactions", "pending_interactions_hidden").await?;
        ensure!(registered.step.run(&ctx, start_input()).await.is_err());
        rename_interactions(&pool, "pending_interactions_hidden", "pending_interactions").await?;
        refuses(lane.as_ref()).await?;

        registered
            .step
            .run(&ctx, start_input())
            .await
            .map_err(|error| anyhow::anyhow!("the start failed: {error:?}"))?;
        ensure!(start.bound().is_some(), "the slot ran the published start");
        ensure!(lane.pending_count(Uuid::from_u128(7)).await? == 0);
        Ok(())
    })
}

/// The count and both holds are refused with the fixed text; a terminal's question is left to
/// the terminal.
async fn refuses(lane: &dyn Interactions) -> Result<()> {
    let session = Uuid::from_u128(7);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let write_timeout = Duration::from_secs(1);
    let arguments = serde_json::Map::new();
    let count = lane.pending_count(session).await.err();
    ensure!(count.is_some_and(|error| error.is::<HoldAuthorityUnavailable>()));
    for interaction in [
        Interaction::Tool {
            name: "Bash",
            arguments: &arguments,
        },
        Interaction::Question {
            question: &Value::Null,
        },
    ] {
        let held = lane
            .resolve(session, "agy", interaction, None, deadline, write_timeout)
            .await
            .err();
        ensure!(held.is_some_and(|error| error.is::<HoldAuthorityUnavailable>()));
    }
    let admission = HoldAdmission {
        authority: None,
        deadline,
        write_timeout,
    };
    let asked = lane
        .terminal_question(session, Hook::Permission, "call", &arguments, admission)
        .await?;
    ensure!(asked.is_none());
    Ok(())
}

fn start_input() -> StepInput<'static> {
    StepInput {
        spawn: SpawnKind::FirstStart,
        restart_horizon_ms: 0,
        drain: None,
        outcome: None,
        barrier: None,
        barrier_complete: None,
    }
}

/// Renames the table as its owner; the pool's runtime role may not.
async fn rename_interactions(pool: &Pool, from: &str, to: &str) -> Result<()> {
    pool.get()
        .await?
        .batch_execute(&format!(
            "RESET ROLE; ALTER TABLE {from} RENAME TO {to}; SET ROLE gobby_daemon_runtime"
        ))
        .await?;
    Ok(())
}

/// The hook lanes and the attention routes read and write one store, and the routes answer
/// through the wake host.
#[tokio::test]
async fn the_hook_door_shares_its_attention_store_with_the_routes() -> Result<()> {
    use crate::front_door::hook_execution::lanes::fixture_handles;
    use crate::lifecycle::worker_handshake::RunnerMode;
    use crate::serve::admin_ports::tests::built;

    let home = tempfile::tempdir()?;
    fs::write(
        home.path().join("machine_id"),
        Uuid::from_u128(1).to_string(),
    )?;
    let pool = test_inputs(home.path()).pool;
    let publisher = FamilyContext::unconfigured().publisher();
    let parts = |extensions| serve_parts(home.path(), &pool, extensions);
    let lanes = fixture_handles(Arc::clone(&pool), Arc::clone(&publisher));
    let mut published = Extensions::default();
    published.insert_shared(lanes.worker_ops);
    published.insert_shared(lanes.activity);
    published.insert_shared(lanes.transcripts);
    published.insert_shared(lanes.tools);
    published.insert_shared(lanes.status);
    published.insert(lanes.broker);
    published.insert(built(RunnerMode::Rust, home.path()).context("the admin ports")?);
    published.insert(RwLock::new(None::<Arc<Route>>));
    let ctx = FamilyContext::new(parts(published));
    let mut served = parts(Extensions::default());
    install(&ctx, &mut served, false).await?;

    let lanes = served
        .extensions
        .get::<LaneHandles>()
        .context("the hook lanes are bound")?;
    let store = served
        .extensions
        .get::<AttentionStore>()
        .context("the attention routes have a store")?;
    assert!(Arc::ptr_eq(&lanes.attention, &store));
    let wake = served
        .extensions
        .get::<NativeAttentionHost>()
        .context("the wake host is bound")?;
    let host = served
        .extensions
        .get::<gobby_agents::host::SharedAttentionHost>()
        .context("the attention routes have a host")?;
    assert!(std::ptr::addr_eq(Arc::as_ptr(&host.0), Arc::as_ptr(&wake)));
    Ok(())
}

/// A stopped runtime drops the spawned shutdown unrun, with the door still inside it. Without
/// the guard each drop would spawn the next until the stack ran out.
#[test]
fn a_door_dropped_on_a_stopped_runtime_spawns_one_shutdown() {
    let home = tempfile::tempdir().expect("a temporary home");
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let door = runtime.block_on(served(home.path()));
    let stopped = runtime.handle().clone();
    drop(runtime);

    let _entered = stopped.enter();
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(door))).is_ok());
}

fn inbox_family_with_lanes(
    mut parts: ContextParts,
    hub: Uuid,
    drain: Option<Arc<HubInboxDrain>>,
) -> Result<FamilyContext> {
    use crate::front_door::hook_execution::lanes::{LaneHandles, fixture_handles};

    let pool = parts
        .serve_pool
        .clone()
        .context("fixture has a serve pool")?;
    // Serve binds both; a Codex hook is refused without the first.
    parts
        .extensions
        .insert(TranscriptHost::new(Arc::clone(&pool), parts.home.clone()));
    parts.extensions.insert(LaneHandles {
        transcripts: Arc::new(TranscriptHost::new(Arc::clone(&pool), parts.home.clone())),
        home: parts.home.clone(),
        user_home: parts.home.join("user-home"),
        hub,
        config: parts.config.clone(),
        drain,
        ..fixture_handles(pool, Arc::clone(&parts.publisher))
    });
    Ok(FamilyContext::new(parts))
}
