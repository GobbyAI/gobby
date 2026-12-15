//! What a native step's constructor receives from the daemon's lease, and what the lease
//! reports about it.

use std::io::{self, Write};
use std::sync::atomic::AtomicUsize;

use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::periodic::NativeStep;
use gobby_core::postgres_pool::Pool;
use serde_json::Map;

use super::*;
use crate::periodic::sweep::{SWEEP_GROUP, SWEEP_STEP};

/// The epoch revision the synthetic family context publishes.
const REVISION: i64 = 7;
/// The service the synthetic family context supplies.
const SERVICE_ID: u32 = 42;
/// Raw text of a constructor failure, which no diagnostic may repeat.
const FAILURE_SENTINEL: &str = "constructor-failure-sentinel";

/// A typed service a constructor reads from the family context.
struct SyntheticService(u32);

/// A frame publisher with no subscribers.
struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// A family context publishing [`REVISION`] over `serve_pool`, holding [`SyntheticService`]
/// when `service`.
pub(super) fn family(home: &Path, service: bool, serve_pool: Option<Arc<Pool>>) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: REVISION,
        active_values: Arc::new(Map::new()),
    });
    let mut extensions = Extensions::new();
    if service {
        extensions.insert(SyntheticService(SERVICE_ID));
    }
    FamilyContext::new(ContextParts {
        publisher: Arc::new(NoFrames),
        backend: None,
        lease: None,
        budget: None,
        serve_pool,
        config,
        home: home.to_owned(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

/// Captures every diagnostic the current thread emits.
#[derive(Clone, Default)]
struct TraceBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for TraceBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        lock(&self.0).extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Builds the daemon's lease over a hub bootstrap with `construct` as its sole native entry,
/// and returns the registry and everything the lease logged. The entry takes the sweep's
/// step, which the lease's loop table holds, so a constructed step can bind.
fn lease_with(
    construct: fn(&NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>>,
    service: bool,
) -> (Arc<Registry>, String) {
    let home = lease_home(HUB_BOOTSTRAP);
    let family = family(home.path(), service, None);
    let entries = [NativeEntry::existing(
        SWEEP_GROUP,
        SWEEP_STEP,
        None,
        false,
        construct,
    )];
    let trace = TraceBuffer::default();
    let writer = trace.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let registry = tracing::subscriber::with_default(subscriber, || {
        super::super::daemon_lease(
            home.path(),
            &entries,
            &BTreeSet::new(),
            None,
            Some(&family),
            false,
            None,
        )
        .0
    });
    let logs = String::from_utf8_lossy(&lock(&trace.0)).into_owned();
    (registry, logs)
}

fn bound(registry: &Registry) -> bool {
    registry
        .bound_natives()
        .iter()
        .any(|step| step == SWEEP_STEP)
}

#[test]
fn periodic_constructor_gets_one_trusted_context() {
    /// What the constructor read: URL, home, epoch revision, a clock and the service.
    type Seen = (String, PathBuf, Option<i64>, bool, Option<u32>);
    static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());
    fn recording(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
        lock(&SEEN).push((
            context.database_url.to_owned(),
            context.home.to_owned(),
            context.family.map(|family| family.config_epoch().revision),
            context.clock.is_some(),
            context
                .family
                .and_then(FamilyContext::extension::<SyntheticService>)
                .map(|service| service.0),
        ));
        probe_native(context)
    }

    let (registry, _) = lease_with(recording, true);
    let seen = std::mem::take(&mut *lock(&SEEN));

    assert_eq!(seen.len(), 1, "the constructor runs once per lease");
    let (url, _, revision, clock, service) = &seen[0];
    assert_eq!(url, LEASE_DATABASE_URL, "the lease's own database URL");
    assert_eq!(
        (*revision, *clock, *service),
        (Some(REVISION), true, Some(SERVICE_ID)),
        "the constructor sees the published epoch, a clock and the family's typed service"
    );
    assert!(bound(&registry), "the constructed step is bound");
}

#[test]
fn periodic_missing_service_leaves_owner_unbound() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn needs_service(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
        CALLS.fetch_add(1, Ordering::SeqCst);
        if context
            .family
            .and_then(FamilyContext::extension::<SyntheticService>)
            .is_none()
        {
            return Err(io::Error::other(format!(
                "{FAILURE_SENTINEL} at {}",
                context.database_url
            )));
        }
        probe_native(context)
    }

    let (registry, logs) = lease_with(needs_service, false);
    let statuses = format!("{:?}", registry.statuses());

    assert_eq!(CALLS.load(Ordering::SeqCst), 1, "the constructor ran");
    assert!(
        !bound(&registry),
        "a step whose service is missing claims nothing"
    );
    for (sentinel, what) in [
        (FAILURE_SENTINEL, "the raw constructor failure"),
        (LEASE_DATABASE_URL, "the lease's database URL"),
    ] {
        assert!(!logs.contains(sentinel), "the logs repeat {what}: {logs}");
        assert!(
            !statuses.contains(sentinel),
            "the group status repeats {what}: {statuses}"
        );
    }
}

#[test]
fn periodic_successful_constructor_omits_url_from_diagnostics() {
    static USED: Mutex<Option<(bool, u32)>> = Mutex::new(None);
    fn reads_url_and_service(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
        let service = context
            .family
            .and_then(FamilyContext::extension::<SyntheticService>)
            .ok_or_else(|| io::Error::other("the synthetic service is missing"))?;
        *lock(&USED) = Some((context.database_url == LEASE_DATABASE_URL, service.0));
        probe_native(context)
    }

    let (registry, logs) = lease_with(reads_url_and_service, true);
    let statuses = format!("{:?}", registry.statuses());

    assert_eq!(
        lock(&USED).take(),
        Some((true, SERVICE_ID)),
        "the constructor read the lease's URL and used the supplied service"
    );
    assert!(bound(&registry), "the constructed step is bound");
    assert!(
        !logs.contains(LEASE_DATABASE_URL),
        "the logs repeat the database URL: {logs}"
    );
    assert!(
        !statuses.contains(LEASE_DATABASE_URL),
        "the group status repeats the database URL: {statuses}"
    );
}
