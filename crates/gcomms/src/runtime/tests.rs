use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, PoolError, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{
    ActivationError, ActiveChannels, AdapterFactory, ChannelRuntime, RetryPolicy, store_outage,
};
use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use crate::model::ChannelConfig;
use crate::polling::{InboundSink, PollingManager, SinkError};
use crate::store::StoreError;

/// A pool outage stays an outage, a closed pool and a bad row stay final, a transaction
/// is an outage only when its pool was, and the decision store's own failures are final.
#[test]
fn store_outage_classifies_each_kind() {
    let cases = [
        (StoreError::Pool(PoolError::AcquireTimeout), true),
        (StoreError::Pool(PoolError::Closed), false),
        (StoreError::Direction, false),
        (
            StoreError::Transaction(TransactionError::Pool(PoolError::AcquireTimeout)),
            true,
        ),
        (
            StoreError::Transaction(TransactionError::Pool(PoolError::Closed)),
            false,
        ),
        (StoreError::Transaction(TransactionError::Aborted), false),
        (StoreError::Insert, false),
        (StoreError::Generation(Uuid::nil()), false),
        (StoreError::MailboxConflict, false),
    ];
    for (error, outage) in cases {
        assert_eq!(store_outage(&error), outage, "{error:?}");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Connect(Uuid),
    Disconnect(Uuid),
}

#[derive(Default)]
struct ConnectionLedger {
    fail_first: AtomicBool,
    events: Mutex<Vec<Event>>,
}

struct Adapter {
    ledger: Arc<ConnectionLedger>,
    channel_id: Mutex<Option<Uuid>>,
}

impl ChannelAdapter for Adapter {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        _: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            *self.channel_id.lock().expect("channel ID") = Some(channel.id);
            self.ledger
                .events
                .lock()
                .expect("connection ledger")
                .push(Event::Connect(channel.id));
            if self.ledger.fail_first.swap(false, Ordering::Relaxed) {
                return Err(AdapterError::Transient("fixture connection failed".into()));
            }
            Ok(())
        })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async move {
            let id = self
                .channel_id
                .lock()
                .expect("channel ID")
                .take()
                .expect("connected channel");
            self.ledger
                .events
                .lock()
                .expect("connection ledger")
                .push(Event::Disconnect(id));
            Ok(())
        })
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        panic!("non-polling fixture attempted inbound delivery");
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        panic!("non-polling fixture attempted acknowledgment");
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        panic!("fixture attempted outbound delivery");
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("fixture attempted outbound attachment");
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("fixture attempted attachment download");
    }
}

struct Factory(Arc<ConnectionLedger>);

impl AdapterFactory for Factory {
    fn adapter(&self, _: &str) -> Option<Arc<dyn ChannelAdapter>> {
        Some(Arc::new(Adapter {
            ledger: Arc::clone(&self.0),
            channel_id: Mutex::default(),
        }))
    }
}

struct NoIo;

impl SecretLookup for NoIo {
    fn resolve(&self, _: &str) -> Option<String> {
        panic!("fixture attempted secret lookup");
    }
}

impl InboundSink for NoIo {
    fn handle_inbound<'a>(
        &'a self,
        _: &'a str,
        _: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        panic!("fixture attempted storage");
    }

    fn idle<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        panic!("fixture attempted idle drain");
    }
}

fn runtime(ledger: &Arc<ConnectionLedger>) -> anyhow::Result<ChannelRuntime> {
    let pool = Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-comms-retry-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    let policy = RetryPolicy::default();
    Ok(ChannelRuntime::new(
        Arc::new(pool),
        Arc::new(Factory(Arc::clone(ledger))),
        Arc::new(NoIo),
        policy,
        Arc::new(PollingManager::new(
            Arc::new(NoIo),
            Duration::from_secs(30),
            policy,
        )),
    ))
}

fn channel(name: &str) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::new_v4(),
        channel_type: "retry-fixture".into(),
        name: name.into(),
        enabled: true,
        config_json: Default::default(),
        webhook_secret: None,
    }
}

/// Both calls were allowed when they began to wait for the transition lock.
#[tokio::test(start_paused = true)]
async fn a_queued_change_does_nothing_once_its_right_ended() -> anyhow::Result<()> {
    let ledger = Arc::new(ConnectionLedger::default());
    let runtime = runtime(&ledger)?;
    let (kept, late) = (channel("kept"), channel("late"));
    runtime.activate(&kept).await?;
    let allowed = AtomicBool::new(true);
    let may = || allowed.load(Ordering::SeqCst);
    let held = runtime.inner.transition.lock().await;
    let (deactivated, activated, ()) = tokio::join!(
        runtime.deactivate_while(&kept.name, Some(&kept), &may),
        runtime.activate_or_retry_while(&late, &may),
        async {
            allowed.store(false, Ordering::SeqCst);
            drop(held);
        },
    );
    assert_eq!((deactivated, activated), (false, false));
    assert!(runtime.is_active(&kept.name));
    assert!(!runtime.is_active(&late.name));
    assert_eq!(
        *ledger.events.lock().expect("connection ledger"),
        [Event::Connect(kept.id)],
    );
    runtime.stop().await;
    Ok(())
}

/// The right ends while the adapter connects, so that adapter is never published.
#[tokio::test(start_paused = true)]
async fn a_connected_adapter_is_not_published_once_the_right_ended() -> anyhow::Result<()> {
    let ledger = Arc::new(ConnectionLedger::default());
    let runtime = runtime(&ledger)?;
    let late = channel("late");
    let unconnected = || ledger.events.lock().expect("connection ledger").is_empty();
    assert!(!runtime.activate_or_retry_while(&late, &unconnected).await);
    assert!(!runtime.is_active(&late.name));
    assert_eq!(
        *ledger.events.lock().expect("connection ledger"),
        [Event::Connect(late.id), Event::Disconnect(late.id)],
    );
    runtime.stop().await;
    Ok(())
}

/// The activation waits behind a stop. The runtime runs again before the activation goes on.
#[tokio::test(start_paused = true)]
async fn an_activation_queued_across_a_restart_connects_nothing() -> anyhow::Result<()> {
    let ledger = Arc::new(ConnectionLedger::default());
    let runtime = runtime(&ledger)?;
    let old = channel("old");
    let stops = runtime.stops();
    let unstopped = || !stops.has_changed().unwrap_or(true);
    let held = runtime.inner.transition.lock().await;
    let ((), activated, ()) = tokio::join!(
        async {
            runtime.stop().await;
            runtime.state().stopping = false;
        },
        runtime.activate_or_retry_while(&old, &unstopped),
        async { drop(held) },
    );
    assert!(!activated);
    assert!(!runtime.is_active(&old.name));
    assert_eq!(*ledger.events.lock().expect("connection ledger"), []);
    runtime.stop().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_retry_snapshot_cannot_replace_a_newer_selection() -> anyhow::Result<()> {
    let ledger = Arc::new(ConnectionLedger {
        fail_first: AtomicBool::new(true),
        ..Default::default()
    });
    let runtime = runtime(&ledger)?;
    let prior = channel("replacement-test");
    let replacement = ChannelConfig {
        id: Uuid::new_v4(),
        ..prior.clone()
    };
    assert!(!runtime.activate_or_retry(&prior).await);
    let (retry_id, generation) = {
        let state = runtime.state();
        let id = state.retries.get(&prior.name).expect("pending retry").id;
        let generation = state.generation(prior.id);
        assert!(state.retry_live(&prior.name, prior.id, generation, id));
        (id, generation)
    };

    let observed = Notify::new();
    let release = Notify::new();
    let (stale, replaced) = tokio::join!(
        async {
            // The retry has already read this row and passed its final pre-activation check.
            let snapshot = prior.clone();
            observed.notify_one();
            release.notified().await;
            runtime
                .activate_at(
                    &snapshot,
                    generation,
                    Some((retry_id, &Notify::new())),
                    &|| true,
                )
                .await
        },
        async {
            observed.notified().await;
            let outcome = runtime.activate(&replacement).await;
            release.notify_one();
            outcome
        },
    );

    replaced?;
    assert_eq!(stale, Err(ActivationError::Superseded));
    let active = runtime
        .active_channel(&prior.name)
        .expect("replacement remains active");
    assert_eq!(active.config.id, replacement.id);
    assert_ne!(runtime.generation(prior.id), generation);
    assert_eq!(
        *ledger.events.lock().expect("connection ledger"),
        [
            Event::Connect(prior.id),
            Event::Disconnect(prior.id),
            Event::Connect(replacement.id)
        ],
    );
    runtime.stop().await;
    Ok(())
}
