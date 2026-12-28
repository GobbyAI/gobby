//! OBS worker-row replacements. The Python scheduler and writer retain ownership until cutover.

use std::io;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use chrono::{DateTime, Utc};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::periodic::{
    AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop,
};
use gobby_core::postgres_pool::Pool;
use gobby_obs::MetricsOwner;
use gobby_obs::maintenance::{self, IterationError};

use super::{Construct, NativeEntry};
use crate::periodic::run_lease::RunLease;

mod resources;

const WAVE1: &str = "CP-WAVE1-CUT";
const WAVE5: &str = "CP-WAVE5-CUT";
const TRACE_RETENTION: &str = "telemetry.trace_retention_days";

pub(super) const TOOL_CLEANUP: NativeEntry = dormant(
    "metrics-cleanup",
    "tool-metrics-cleanup",
    WAVE1,
    true,
    tool_cleanup,
);
pub(super) const ARCHIVE: NativeEntry =
    dormant("metrics-archive", "metrics-archive", WAVE1, true, archive);
pub(super) const SPANS: NativeEntry = dormant("span-cleanup", "span-cleanup", WAVE1, true, spans);
pub(super) const OBSERVATIONS: NativeEntry = dormant(
    "unmodeled-observation-cleanup",
    "unmodeled-observation-cleanup",
    WAVE1,
    true,
    observations,
);
pub(super) const SNAPSHOT: NativeEntry = NativeEntry::existing(
    "metric-snapshot",
    "metric-snapshot",
    Some("obs"),
    true,
    snapshot,
)
.cut(WAVE5, snapshot_owned);
pub(super) const RESOURCES: NativeEntry = dormant(
    "resource-monitor",
    "resource-monitor",
    WAVE1,
    false,
    resources::bind,
);

const fn dormant(
    group: &'static str,
    step: &'static str,
    cut: &'static str,
    hub_only: bool,
    construct: Construct,
) -> NativeEntry {
    NativeEntry::existing(group, step, Some("obs"), hub_only, construct).cut(cut, cut_active)
}

// Activation needs an exclusive owner switch. Snapshot activation must also switch
// /api/metrics/current away from reading the newest stored Python snapshot.
fn cut_active(_id: &str, _context: &NativeContext<'_>) -> bool {
    false
}

fn snapshot_owned(_id: &str, context: &NativeContext<'_>) -> bool {
    context
        .family
        .is_some_and(|ctx| MetricsOwner::from_context(ctx) == MetricsOwner::Native)
}

fn tool_cleanup(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    bind(context, DatabasePass::ToolCleanup)
}

fn archive(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    bind(context, DatabasePass::Archive)
}

fn spans(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    bind(context, DatabasePass::Spans)
}

fn observations(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    bind(context, DatabasePass::Observations)
}

fn snapshot(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let started = context
        .family
        .and_then(FamilyContext::extension::<gobby_obs::MetricsStarted>)
        .ok_or_else(|| io::Error::other("metric snapshot requires the process start clock"))?;
    bind(context, DatabasePass::Snapshot(started.0))
}

fn bind(context: &NativeContext<'_>, pass: DatabasePass) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("OBS maintenance requires a family context"))?;
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("OBS maintenance requires a lease fence"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| io::Error::other("OBS maintenance requires the shared serve pool"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| {
        io::Error::other("OBS maintenance requires the matching serve pool fence")
    })?;
    Ok(Arc::new(DatabaseStep {
        family: family.clone(),
        pass,
        lease,
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

#[derive(Clone, Copy)]
enum DatabasePass {
    ToolCleanup,
    Archive,
    Spans,
    Observations,
    Snapshot(Instant),
}

struct DatabaseStep {
    family: FamilyContext,
    pass: DatabasePass,
    lease: RunLease,
    clock: fn() -> SystemTime,
}

impl NativeStep for DatabaseStep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, attempt: Option<&AttemptContext>) -> NativeFuture {
        let (epoch, anchor) = attempt.map_or_else(
            || (self.family.config_epoch(), (self.clock)()),
            |attempt| (attempt.epoch.clone(), attempt.utc_anchor),
        );
        let pass = self.pass;
        let lease = self.lease.clone();
        Box::pin(self.lease.clone().run(async move {
            if *stop.0.borrow() {
                return outcome(Ok(0));
            }
            outcome(run_pass(pass, lease.pool(), &epoch, anchor.into()).await)
        }))
    }
}

async fn run_pass(
    pass: DatabasePass,
    pool: &Pool,
    epoch: &ConfigEpoch,
    now: DateTime<Utc>,
) -> Result<u64, String> {
    let result = match pass {
        DatabasePass::ToolCleanup => {
            maintenance::cleanup_tool_metrics(pool, now, maintenance::TOOL_CLEANUP_RETENTION_DAYS)
                .await
        }
        DatabasePass::Archive => {
            maintenance::archive_tool_events(pool, now, maintenance::TOOL_ARCHIVE_RETENTION_DAYS)
                .await
        }
        DatabasePass::Spans => {
            let days = match epoch.active_values.get(TRACE_RETENTION) {
                None => Some(maintenance::SPAN_RETENTION_DAYS),
                Some(value) => value
                    .as_i64()
                    .and_then(|days| i32::try_from(days).ok())
                    .filter(|days| *days > 0),
            }
            .ok_or_else(|| format!("invalid OBS retention setting {TRACE_RETENTION}"))?;
            maintenance::cleanup_spans(pool, now, days).await
        }
        DatabasePass::Observations => {
            maintenance::cleanup_observations(pool, now, maintenance::OBSERVATION_RETENTION_DAYS)
                .await
        }
        DatabasePass::Snapshot(started) => snapshot_pass(pool, now, started).await,
    };
    result.map_err(|error| {
        match error {
            IterationError::InvalidToolRetention => "invalid tool metric retention",
            IterationError::CutoffOutOfRange => "OBS retention cutoff is out of range",
            IterationError::Database(_) => "OBS maintenance transaction failed",
        }
        .to_owned()
    })
}

async fn snapshot_pass(
    pool: &Pool,
    now: DateTime<Utc>,
    started: Instant,
) -> Result<u64, IterationError> {
    let payload = gobby_obs::collect_current_metrics(started);
    maintenance::snapshot_periodic_metrics(
        pool,
        now,
        maintenance::METRIC_SNAPSHOT_RETENTION_HOURS,
        &payload,
    )
    .await
}

fn outcome(result: Result<u64, String>) -> NativeOutcome {
    match result {
        Ok(count) => NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count: Some(count),
        },
        Err(error) => NativeOutcome {
            ok: false,
            error: Some(error),
            next_delay: None,
            count: None,
        },
    }
}
