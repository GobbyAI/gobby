//! The provider capacity service (Python `capacity_service.py`): persisted quota
//! components per machine and provider, refreshed from usage reporters, and read as one
//! four-state snapshot.

mod agy;
mod alerts;
mod components;
mod instant;
mod reporter;
mod signals;
mod store;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::JoinSet;

pub(super) use agy::AgyUsage;
pub use alerts::{AlertEdge, AlertSink};
use components::PaneHints;
pub use components::{
    ComponentState, QuotaAggregate, QuotaComponent, QuotaObservation, QuotaState, UsageWindow,
    component_key,
};
pub use instant::Instant;
pub use reporter::{
    Clock, SupportRecord, SupportResolver, SystemClock, TransientFailure, UsageReport,
    UsageReporter,
};
pub use signals::{TranscriptQuotaSignal, fold_transcript_quota, reads_quota};
use store::{CapacityRecord, RowWrite};

/// A reporter provider's persisted read is reused while it is at most this old.
const FRESHNESS_MICROS: i64 = 60 * 1_000_000;
const MAX_CAS_ATTEMPTS: usize = 5;
/// The pane-hint alert section the row carries; observe writes it back unchanged.
const HINT_SECTION: &str = "pane_hint_alerts";

#[derive(Clone, Debug)]
pub enum UsageError {
    /// The provider name is blank.
    EmptyProvider,
    /// Concurrent writers kept moving the provider row past this writer's compare-and-set.
    Contention(String),
    Store(Arc<TransactionError>),
    /// A persisted row does not hold the shape this service writes.
    Corrupt(String),
    /// The shared refresh worker ended without publishing its result.
    RefreshInterrupted,
}

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyProvider => f.write_str("provider must be non-empty"),
            Self::Contention(provider) => write!(
                f,
                "provider capacity write for {provider:?} kept losing compare-and-set"
            ),
            Self::Store(error) => fmt::Display::fmt(error, f),
            Self::Corrupt(message) => f.write_str(message),
            Self::RefreshInterrupted => f.write_str("provider capacity refresh interrupted"),
        }
    }
}

impl std::error::Error for UsageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<TransactionError> for UsageError {
    fn from(error: TransactionError) -> Self {
        Self::Store(Arc::new(error))
    }
}

/// The four-state provider capacity shape every consumer reads.
#[derive(Clone, Debug)]
pub struct CapacitySnapshot {
    pub provider: String,
    pub supported: bool,
    pub state: QuotaState,
    pub observed_at: Option<Instant>,
    pub windows: Vec<UsageWindow>,
    pub reason: Option<String>,
    pub source_version: Option<String>,
    pub details: Value,
}

impl CapacitySnapshot {
    /// The unavailable or unsupported shape.
    pub fn unknown(provider: &str, reason: &str) -> Self {
        Self {
            provider: provider.to_owned(),
            supported: false,
            state: QuotaState::Unknown,
            observed_at: None,
            windows: Vec::new(),
            reason: Some(reason.to_owned()),
            source_version: None,
            details: json!({}),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider,
            "supported": self.supported,
            "state": self.state.as_str(),
            "observed_at": self.observed_at.map(|at| at.to_string()),
            "windows": self.windows.iter().map(UsageWindow::to_json).collect::<Vec<_>>(),
            "reason": self.reason,
            "source_version": self.source_version,
            "details": self.details,
        })
    }
}

/// The single owner of capacity refresh, persistence, and normalization for one machine.
pub struct UsageService {
    pool: Arc<Pool>,
    machine_id: String,
    reporters: HashMap<String, Arc<dyn UsageReporter>>,
    support: HashMap<String, Arc<dyn SupportResolver>>,
    clock: Arc<dyn Clock>,
    write_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    inflight: Mutex<HashMap<String, FlightReceiver>>,
    alert_sink: Option<Arc<dyn AlertSink>>,
    /// Scheduled alert deliveries; dropping the service aborts any still pending.
    deliveries: Mutex<JoinSet<()>>,
}

type FlightReceiver = watch::Receiver<Option<Result<CapacitySnapshot, UsageError>>>;

/// Clear the operation even if its task unwinds before sending a result.
struct FlightGuard {
    service: Arc<UsageService>,
    provider: String,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.service
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.provider);
    }
}

impl UsageService {
    /// A service over `machine_id`'s rows with no usage reporters, on the wall clock.
    pub fn new(pool: Arc<Pool>, machine_id: impl Into<String>) -> Self {
        Self {
            pool,
            machine_id: machine_id.into(),
            reporters: HashMap::new(),
            support: HashMap::new(),
            clock: Arc::new(SystemClock),
            write_locks: Mutex::default(),
            inflight: Mutex::default(),
            alert_sink: None,
            deliveries: Mutex::default(),
        }
    }

    /// Hand each committed observation's quota alert edges to `sink`, after the write.
    #[must_use]
    pub fn with_alert_sink(mut self, sink: Arc<dyn AlertSink>) -> Self {
        self.alert_sink = Some(sink);
        self
    }

    /// Wait until every alert delivery scheduled before this call has finished.
    #[cfg(feature = "test-seams")]
    pub async fn alerts_delivered(&self) {
        let mut pending = std::mem::take(
            &mut *self
                .deliveries
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        while pending.join_next().await.is_some() {}
    }

    /// Deliver `edges` in order as one background task, outside the provider write lock.
    fn schedule_alerts(&self, edges: Vec<AlertEdge>) {
        let Some(sink) = self.alert_sink.clone() else {
            return;
        };
        if edges.is_empty() {
            return;
        }
        let mut deliveries = self
            .deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while deliveries.try_join_next().is_some() {}
        deliveries.spawn(async move {
            for edge in edges {
                sink.send(edge).await;
            }
        });
    }

    /// Refresh `provider` from `reporter` when its persisted read is stale.
    #[must_use]
    pub fn with_reporter(mut self, provider: &str, reporter: Arc<dyn UsageReporter>) -> Self {
        self.reporters.insert(provider.to_owned(), reporter);
        self
    }

    /// Check `provider`'s support through `resolver` before each refresh.
    #[must_use]
    pub fn with_support(mut self, provider: &str, resolver: Arc<dyn SupportResolver>) -> Self {
        self.support.insert(provider.to_owned(), resolver);
        self
    }

    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The persisted read; a reporter provider refreshes when its last read is stale.
    pub async fn get(self: &Arc<Self>, provider: &str) -> Result<CapacitySnapshot, UsageError> {
        self.join_operation(provider_name(provider)?, false).await
    }

    async fn get_once(&self, provider: &str) -> Result<CapacitySnapshot, UsageError> {
        let record = self.load(provider).await?;
        if !self.reporters.contains_key(provider) {
            return self.read(provider, record.as_ref());
        }
        let aggregate = self.aggregate(record.as_ref())?;
        if let Some(observed_at) = aggregate.observed_at
            && self.clock.now().since(observed_at).max(0) <= FRESHNESS_MICROS
        {
            return Ok(snapshot(
                provider,
                aggregate,
                record.map(|record| record.source_version),
            ));
        }
        self.refresh_with_fallback(provider, record.as_ref()).await
    }

    /// One forced refresh, keeping the last success on a transient failure.
    pub async fn refresh(self: &Arc<Self>, provider: &str) -> Result<CapacitySnapshot, UsageError> {
        self.join_operation(provider_name(provider)?, true).await
    }

    async fn refresh_once(&self, provider: &str) -> Result<CapacitySnapshot, UsageError> {
        let record = self.load(provider).await?;
        if !self.reporters.contains_key(provider) {
            return self.read(provider, record.as_ref());
        }
        self.refresh_with_fallback(provider, record.as_ref()).await
    }

    /// One in-flight operation per provider in this machine's service. A detached
    /// worker owns the read and refresh, so dropping any waiter cannot cancel peers.
    async fn join_operation(
        self: &Arc<Self>,
        provider: String,
        force: bool,
    ) -> Result<CapacitySnapshot, UsageError> {
        let mut receiver = {
            let mut flights = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(receiver) = flights.get(&provider) {
                receiver.clone()
            } else {
                let (sender, receiver) = watch::channel(None);
                flights.insert(provider.clone(), receiver.clone());
                let guard = FlightGuard {
                    service: Arc::clone(self),
                    provider,
                };
                // The watch channel is the worker's completion handle. Waiters
                // see its result or a closed channel if the worker is interrupted.
                tokio::spawn(async move {
                    let result = if force {
                        guard.service.refresh_once(&guard.provider).await
                    } else {
                        guard.service.get_once(&guard.provider).await
                    };
                    drop(guard);
                    sender.send_replace(Some(result));
                });
                receiver
            }
        };
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            receiver
                .changed()
                .await
                .map_err(|_| UsageError::RefreshInterrupted)?;
        }
    }

    /// Admit verified components through the per-provider compare-and-set and return the read.
    /// The committed write's alert edges go to the alert sink after the write lock is released.
    pub async fn observe(
        &self,
        observation: &QuotaObservation,
    ) -> Result<CapacitySnapshot, UsageError> {
        let provider = provider_name(&observation.provider)?;
        let (snapshot, edges) = {
            let lock = self.write_lock(&provider);
            let _held = lock.lock().await;
            self.observe_locked(&provider, observation).await?
        };
        self.schedule_alerts(edges);
        Ok(snapshot)
    }

    /// Records the quota readings from one session transcript pass.
    pub async fn observe_transcript_quota(
        &self,
        provider: &str,
        source_key: &str,
        signals: &[TranscriptQuotaSignal<'_>],
    ) -> Result<(), UsageError> {
        if let Some(observation) = fold_transcript_quota(provider, source_key, signals) {
            self.observe(&observation).await?;
        }
        Ok(())
    }

    /// One observe under the provider write lock: the read, and the committed attempt's edges.
    async fn observe_locked(
        &self,
        provider: &str,
        observation: &QuotaObservation,
    ) -> Result<(CapacitySnapshot, Vec<AlertEdge>), UsageError> {
        for _ in 0..MAX_CAS_ATTEMPTS {
            let record = self.load(provider).await?;
            let (components, pane_hints) = decode(record.as_ref())?;
            let (merged, outcomes) =
                components::merge_components(&components, &observation.components);
            if !outcomes.values().any(|accepted| *accepted) {
                return Ok((self.read(provider, record.as_ref())?, Vec::new()));
            }
            let admitted: Vec<QuotaComponent> = observation
                .components
                .iter()
                .filter(|component| outcomes.get(component.key.as_str()) == Some(&true))
                .cloned()
                .collect();
            let mut details = record
                .as_ref()
                .map(|record| record.details.clone())
                .unwrap_or_default();
            let (quota_alerts, edges) = alerts::transition(&details, provider, &admitted);
            let now = self.clock.now();
            let aggregate = components::aggregate_components(&merged, now);
            let (quota_components, pane_hints) =
                components::encode_quota_details(&merged, &pane_hints)?;
            details.insert("quota_components".to_owned(), quota_components);
            details.insert("pane_hints".to_owned(), pane_hints);
            details.remove(alerts::QUOTA_SECTION);
            details.insert(
                alerts::QUOTA_SECTION.to_owned(),
                Value::Object(quota_alerts),
            );
            let carried = match details.remove(HINT_SECTION) {
                Some(Value::Object(section)) => section,
                _ => Map::new(),
            };
            details.insert(HINT_SECTION.to_owned(), Value::Object(carried));
            let exhausted = merged
                .values()
                .any(|component| component.state == ComponentState::Exhausted);
            let write = RowWrite {
                provider,
                state: if exhausted { "exhausted" } else { "available" },
                observed_at: record
                    .as_ref()
                    .map_or(now, |record| now.max(record.observed_at.next())),
                windows: aggregate.windows.iter().map(UsageWindow::to_json).collect(),
                reason: aggregate.reason,
                source_version: &observation.source_version,
                details: Value::Object(details),
                expected: record.as_ref().map(|record| record.observed_at),
            };
            if store::upsert(&self.pool, &self.machine_id, &write).await? {
                let read = snapshot(
                    provider,
                    aggregate,
                    Some(observation.source_version.clone()),
                );
                return Ok((read, edges));
            }
        }
        Err(UsageError::Contention(provider.to_owned()))
    }

    async fn refresh_with_fallback(
        &self,
        provider: &str,
        record: Option<&CapacityRecord>,
    ) -> Result<CapacitySnapshot, UsageError> {
        let mut source_version = "unknown".to_owned();
        if let Some(resolver) = self.support.get(provider) {
            let support = resolver.resolve().await;
            if !support.supported {
                return Ok(CapacitySnapshot::unknown(provider, &support.reason));
            }
            if let Some(version) = support.installed_version {
                source_version = version;
            }
        }
        let report = match self.reporters[provider].report().await {
            Ok(report) => report,
            Err(failure) => return self.stale(provider, record, failure.reason),
        };
        if report.provider != provider {
            let reason = format!("reporter returned provider '{}'", report.provider);
            return self.stale(provider, record, reason);
        }
        if !report.supported {
            let reason = "reporter returned an unsupported success snapshot".to_owned();
            return self.stale(provider, record, reason);
        }
        self.observe(&reporter::normalize_report(&report, source_version))
            .await
    }

    /// The last success after a transient failure; aged components read stale.
    fn stale(
        &self,
        provider: &str,
        record: Option<&CapacityRecord>,
        reason: String,
    ) -> Result<CapacitySnapshot, UsageError> {
        let aggregate = self.aggregate(record)?;
        let source_version = record.map(|record| record.source_version.clone());
        Ok(match aggregate.state {
            QuotaState::Unknown => CapacitySnapshot::unknown(provider, &reason),
            QuotaState::Exhausted => snapshot(provider, aggregate, source_version),
            QuotaState::Available | QuotaState::Stale => CapacitySnapshot {
                provider: provider.to_owned(),
                supported: true,
                state: QuotaState::Stale,
                observed_at: aggregate.observed_at,
                windows: aggregate.windows,
                reason: Some(reason),
                source_version,
                details: aggregate.details,
            },
        })
    }

    fn read(
        &self,
        provider: &str,
        record: Option<&CapacityRecord>,
    ) -> Result<CapacitySnapshot, UsageError> {
        let aggregate = self.aggregate(record)?;
        let source_version = record.map(|record| record.source_version.clone());
        Ok(snapshot(provider, aggregate, source_version))
    }

    fn aggregate(&self, record: Option<&CapacityRecord>) -> Result<QuotaAggregate, UsageError> {
        let (components, _) = decode(record)?;
        Ok(components::aggregate_components(
            &components,
            self.clock.now(),
        ))
    }

    async fn load(&self, provider: &str) -> Result<Option<CapacityRecord>, UsageError> {
        store::get(&self.pool, &self.machine_id, provider).await
    }

    fn write_lock(&self, provider: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .write_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(locks.entry(provider.to_owned()).or_default())
    }
}

fn decode(
    record: Option<&CapacityRecord>,
) -> Result<(BTreeMap<String, QuotaComponent>, PaneHints), UsageError> {
    match record {
        Some(record) => components::decode_quota_details(&record.details),
        None => Ok(Default::default()),
    }
}

fn snapshot(
    provider: &str,
    aggregate: QuotaAggregate,
    source_version: Option<String>,
) -> CapacitySnapshot {
    if aggregate.state == QuotaState::Unknown {
        return CapacitySnapshot::unknown(provider, &format!("no {provider} quota observation"));
    }
    CapacitySnapshot {
        provider: provider.to_owned(),
        supported: true,
        state: aggregate.state,
        observed_at: aggregate.observed_at,
        windows: aggregate.windows,
        reason: aggregate.reason.map(str::to_owned),
        source_version,
        details: aggregate.details,
    }
}

/// Python's `_provider_name`: trimmed and case-folded, never blank.
fn provider_name(provider: &str) -> Result<String, UsageError> {
    let normalized = provider.trim().to_lowercase();
    if normalized.is_empty() {
        return Err(UsageError::EmptyProvider);
    }
    Ok(normalized)
}
