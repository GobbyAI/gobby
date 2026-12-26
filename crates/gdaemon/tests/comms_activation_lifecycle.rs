//! Tests for dormant communications composition and its activation boundaries.

use std::collections::VecDeque;
use std::future::pending;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::inbound::files::StoredInboundAttachment;
use gobby_comms::inbound::{
    AppliedQuestion, HubInboundSink, InboundCall, InboundComms, InboundIdentity,
    OperatorQuestionClaim, OperatorQuestionFeedback, OperatorTarget, QuestionRoute,
};
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::polling::{InboundSink, PollingManager, SinkError};
use gobby_comms::runtime::{
    ActivationError, ActiveChannels, AdapterFactory, ChannelRuntime, RetryPolicy,
};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_actions::{ActionSession, OperatorConversation};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::postgres_pool::{Pool, PoolError, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::comms_activation::{CommsActions, CommsActivation, NativeCommsInputs};
use gobby_runtime::secrets::SecretStore;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use uuid::Uuid;

const CHANNEL: &str = "activation-test";

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Connect(Uuid),
    Poll(Uuid),
    PollCancelled(Uuid),
    Disconnect(Uuid),
    Batch(Option<Uuid>),
    Idle(Option<Uuid>),
    Acknowledge(Uuid),
}

struct CancelProbe<'a>(&'a ProbeAdapter);

impl Drop for CancelProbe<'_> {
    fn drop(&mut self) {
        let _ = self.0.events.send(Event::PollCancelled(self.0.id));
    }
}

enum PollResponse {
    WaitForCancellation,
    Delivery {
        release: Notify,
        messages: Mutex<Vec<InboundMessage>>,
    },
}

struct ProbeAdapter {
    id: Uuid,
    events: mpsc::UnboundedSender<Event>,
    poll: PollResponse,
    connect_release: Option<Notify>,
    fail_connect: bool,
}

impl ProbeAdapter {
    fn new(id: Uuid, events: &mpsc::UnboundedSender<Event>, poll: PollResponse) -> Self {
        Self {
            id,
            events: events.clone(),
            poll,
            connect_release: None,
            fail_connect: false,
        }
    }

    fn report(&self, event: Event) {
        self.events.send(event).expect("fixture event receiver");
    }

    fn release_delivery(&self) {
        let PollResponse::Delivery { release, .. } = &self.poll else {
            panic!("fixture did not configure a delivery");
        };
        release.notify_one();
    }
}

impl ChannelAdapter for ProbeAdapter {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        true
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        _: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            assert_eq!(channel.id, self.id);
            self.report(Event::Connect(self.id));
            if let Some(release) = &self.connect_release {
                release.notified().await;
            }
            if self.fail_connect {
                return Err(AdapterError::Config("fixture connection refused".into()));
            }
            Ok(())
        })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async move {
            self.report(Event::Disconnect(self.id));
            Ok(())
        })
    }

    fn inbound<'a>(&'a self, mode: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async move {
            assert!(matches!(mode, InboundDelivery::Poll));
            self.report(Event::Poll(self.id));
            match &self.poll {
                PollResponse::WaitForCancellation => {
                    let _probe = CancelProbe(self);
                    pending().await
                }
                PollResponse::Delivery { release, messages } => {
                    release.notified().await;
                    Ok(std::mem::take(
                        &mut *messages.lock().expect("fixture messages"),
                    ))
                }
            }
        })
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            assert_eq!(stored.len(), 1);
            self.report(Event::Acknowledge(self.id));
            Ok(())
        })
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        panic!("lifecycle fixture must not send messages")
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("lifecycle fixture must not send files")
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("lifecycle fixture must not fetch files")
    }
}

struct QueueFactory(Mutex<VecDeque<Arc<dyn ChannelAdapter>>>);

impl AdapterFactory for QueueFactory {
    fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>> {
        assert_eq!(channel_type, "activation-fixture");
        self.0.lock().expect("fixture factory").pop_front()
    }
}

struct NoSecrets;

impl SecretLookup for NoSecrets {
    fn resolve(&self, _: &str) -> Option<String> {
        panic!("lifecycle fixture must not read secrets")
    }
}

struct IdentitySink {
    current: Mutex<Uuid>,
    events: mpsc::UnboundedSender<Event>,
}

impl IdentitySink {
    fn verify(&self, id: Uuid) -> Result<(), SinkError> {
        if *self.current.lock().expect("fixture identity") == id {
            Ok(())
        } else {
            Err("stale channel".into())
        }
    }

    fn report(&self, event: Event) {
        self.events.send(event).expect("fixture event receiver");
    }
}

impl InboundSink for IdentitySink {
    fn handle_inbound<'a>(
        &'a self,
        name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async move {
            assert_eq!(name, CHANNEL);
            self.report(Event::Batch(None));
            Ok(messages)
        })
    }

    fn handle_verified_inbound<'a>(
        &'a self,
        name: &'a str,
        id: Uuid,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async move {
            assert_eq!(name, CHANNEL);
            self.report(Event::Batch(Some(id)));
            self.verify(id)?;
            Ok(messages)
        })
    }

    fn idle<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async move {
            assert_eq!(name, CHANNEL);
            self.report(Event::Idle(None));
            Ok(())
        })
    }

    fn idle_verified<'a>(&'a self, name: &'a str, id: Uuid) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async move {
            assert_eq!(name, CHANNEL);
            self.report(Event::Idle(Some(id)));
            self.verify(id)
        })
    }
}

/// Expose only the lookup allowed before a stale poll is rejected.
struct ChannelLookup {
    channel: ChannelConfig,
    reads: AtomicUsize,
}

impl ChannelLookup {
    fn new(channel: ChannelConfig) -> Arc<Self> {
        Arc::new(Self {
            channel,
            reads: AtomicUsize::new(0),
        })
    }
}

impl InboundComms for ChannelLookup {
    fn channel<'a>(&'a self, name: &'a str) -> InboundCall<'a, Option<ChannelConfig>> {
        Box::pin(async move {
            assert_eq!(name, self.channel.name);
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(Some(self.channel.clone()))
        })
    }

    fn bind_first_sender<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        panic!("stale poll bound a sender")
    }

    fn message_by_key<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        panic!("stale poll reached message deduplication")
    }

    fn outbound_reply<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        panic!("stale poll reached reply routing")
    }

    fn identity<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<InboundIdentity>> {
        panic!("stale poll reached identity lookup")
    }

    fn upsert_identity(&self, _: InboundIdentity, _: bool) -> InboundCall<'_, Uuid> {
        panic!("stale poll persisted an identity")
    }

    fn session(&self, _: Uuid) -> InboundCall<'_, Option<ActionSession>> {
        panic!("stale poll reached session lookup")
    }

    fn register_session<'a>(&'a self, _: &'a str) -> InboundCall<'a, Uuid> {
        panic!("stale poll registered a session")
    }

    fn attached_session<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<Uuid>> {
        panic!("stale poll reached binding lookup")
    }

    fn track_thread<'a>(&'a self, _: Uuid, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        panic!("stale poll persisted a thread")
    }

    fn insert<'a>(
        &'a self,
        _: &'a CommsMessage,
        _: &'a [StoredInboundAttachment],
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        panic!("stale poll persisted a message")
    }

    fn settle_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        panic!("stale poll settled a callback")
    }

    fn accept_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        panic!("stale poll accepted a callback")
    }

    fn handle_session_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        assert_eq!(
            channel.id, self.channel.id,
            "stale poll applied a session action"
        );
        Box::pin(async { Ok(true) })
    }

    fn emit_message_received<'a>(&'a self, _: &'a CommsMessage) -> InboundCall<'a, ()> {
        panic!("stale poll emitted a receipt")
    }

    fn operator_conversation<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        panic!("stale poll reached the operator drain")
    }

    fn reconcile_operator_target<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
    ) -> InboundCall<'a, OperatorTarget> {
        panic!("stale poll reconciled an operator target")
    }

    fn claim_offline_notice<'a>(&'a self, _: Uuid, _: &'a str, _: Uuid) -> InboundCall<'a, bool> {
        unreachable!("no offline operator target")
    }

    fn recover_operator_messages(&self, _: Uuid) -> InboundCall<'_, Vec<CommsMessage>> {
        panic!("stale poll recovered operator messages")
    }

    fn get_message(&self, _: Uuid) -> InboundCall<'_, Option<CommsMessage>> {
        panic!("stale poll reached message lookup")
    }

    fn handle_operator_action<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        panic!("stale poll dispatched an operator action")
    }

    fn classify_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, QuestionRoute> {
        panic!("stale poll classified an operator question")
    }

    fn claim_operator_question<'a>(
        &'a self,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool> {
        panic!("stale poll claimed an operator question")
    }

    fn apply_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion> {
        panic!("stale poll applied an operator question")
    }

    fn complete_operator_message(&self, _: Uuid, _: Uuid) -> InboundCall<'_, ()> {
        panic!("stale poll completed an operator message")
    }

    fn operator_question_feedback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
        _: Option<&'a str>,
        _: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()> {
        panic!("stale poll emitted operator feedback")
    }
}

struct EmptyChannels;

impl ActiveChannels for EmptyChannels {
    fn active_channel(&self, _: &str) -> Option<gobby_comms::runtime::ActiveChannel> {
        None
    }

    fn active_channels(&self) -> Vec<gobby_comms::runtime::ActiveChannel> {
        Vec::new()
    }
}

fn make_files_home(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path.join("comms_attachments"))
}

fn unused_pool() -> Result<Arc<Pool>, PoolError> {
    // Direct activation and teardown never acquire a connection from this pool.
    Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-comms-activation-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .map(Arc::new)
}

fn channel(id: Uuid, name: &str) -> ChannelConfig {
    ChannelConfig {
        id,
        channel_type: "activation-fixture".into(),
        name: name.into(),
        enabled: true,
        config_json: Default::default(),
        webhook_secret: None,
    }
}

async fn next(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    timeout(Duration::from_secs(3), events.recv())
        .await
        .expect("expected an adapter or sink event")
        .expect("event source closed")
}

#[tokio::test]
async fn native_lifecycle_replaces_and_stops_owned_tasks() -> Result<()> {
    let (events, mut observed) = mpsc::unbounded_channel();
    let failed = channel(Uuid::new_v4(), "failed");
    let superseded = channel(Uuid::new_v4(), "superseded");
    let first = channel(Uuid::new_v4(), CHANNEL);
    let overtaken = channel(Uuid::new_v4(), CHANNEL);
    let replacement = channel(Uuid::new_v4(), CHANNEL);
    let mut failed_adapter =
        ProbeAdapter::new(failed.id, &events, PollResponse::WaitForCancellation);
    failed_adapter.fail_connect = true;
    let mut slow = ProbeAdapter::new(superseded.id, &events, PollResponse::WaitForCancellation);
    slow.connect_release = Some(Notify::new());
    let slow = Arc::new(slow);
    let first_adapter = Arc::new(ProbeAdapter::new(
        first.id,
        &events,
        PollResponse::WaitForCancellation,
    ));
    let mut late = ProbeAdapter::new(overtaken.id, &events, PollResponse::WaitForCancellation);
    late.connect_release = Some(Notify::new());
    let late = Arc::new(late);
    let replacement_adapter = Arc::new(ProbeAdapter::new(
        replacement.id,
        &events,
        PollResponse::WaitForCancellation,
    ));
    let adapters: VecDeque<Arc<dyn ChannelAdapter>> = VecDeque::from([
        Arc::new(failed_adapter) as Arc<dyn ChannelAdapter>,
        slow.clone(),
        first_adapter.clone(),
        late.clone(),
        replacement_adapter.clone(),
    ]);
    let sink = Arc::new(IdentitySink {
        current: Mutex::new(first.id),
        events,
    });
    let polling = Arc::new(PollingManager::new(
        sink,
        Duration::from_secs(30),
        RetryPolicy::default(),
    ));
    let runtime = ChannelRuntime::new(
        unused_pool()?,
        Arc::new(QueueFactory(Mutex::new(adapters))),
        Arc::new(NoSecrets),
        RetryPolicy::default(),
        Arc::clone(&polling),
    );
    assert!(
        observed.try_recv().is_err(),
        "construction opened a provider connection"
    );

    assert!(runtime.activate(&failed).await.is_err());
    assert_eq!(next(&mut observed).await, Event::Connect(failed.id));
    assert_eq!(next(&mut observed).await, Event::Disconnect(failed.id));
    assert!(!runtime.is_active(&failed.name));
    assert!(!polling.is_polling(&failed.name));

    let connect = tokio::spawn({
        let runtime = runtime.clone();
        let superseded = superseded.clone();
        async move { runtime.activate(&superseded).await }
    });
    assert_eq!(next(&mut observed).await, Event::Connect(superseded.id));
    timeout(Duration::from_secs(3), async {
        tokio::join!(
            biased;
            runtime.deactivate(&superseded.name, Some(&superseded)),
            async { slow.connect_release.as_ref().expect("fixture release").notify_one() },
        );
    })
    .await
    .context("superseded activation did not settle")?;
    assert_eq!(connect.await?, Err(ActivationError::Superseded));
    assert_eq!(next(&mut observed).await, Event::Disconnect(superseded.id));
    assert!(!runtime.is_active(&superseded.name));
    assert!(!polling.is_polling(&superseded.name));

    assert!(runtime.activate_or_retry(&first).await);
    assert_eq!(next(&mut observed).await, Event::Connect(first.id));
    assert!(
        polling.is_polling(CHANNEL),
        "activation must start the selected adapter's poll"
    );
    assert_eq!(next(&mut observed).await, Event::Poll(first.id));
    assert!(runtime.activate_or_retry(&first).await);
    assert!(
        observed.try_recv().is_err(),
        "already-active channel opened twice"
    );

    let late_connect = tokio::spawn({
        let runtime = runtime.clone();
        let overtaken = overtaken.clone();
        async move { runtime.activate(&overtaken).await }
    });
    assert_eq!(next(&mut observed).await, Event::Connect(overtaken.id));
    runtime.activate(&replacement).await?;
    let mut retired = Vec::new();
    loop {
        let event = next(&mut observed).await;
        if event == Event::Poll(replacement.id) {
            break;
        }
        if event != Event::Connect(replacement.id) {
            retired.push(event);
        }
        assert!(
            retired.len() <= 2,
            "unexpected replacement events: {retired:?}"
        );
    }
    assert_eq!(
        retired,
        [Event::PollCancelled(first.id), Event::Disconnect(first.id)]
    );
    late.connect_release
        .as_ref()
        .expect("fixture release")
        .notify_one();
    assert_eq!(
        timeout(Duration::from_secs(3), late_connect).await??,
        Err(ActivationError::Superseded)
    );
    assert_eq!(next(&mut observed).await, Event::Disconnect(overtaken.id));
    let active = runtime
        .active_channel(CHANNEL)
        .context("published replacement")?;
    assert_eq!(active.config.id, replacement.id);
    let expected: Arc<dyn ChannelAdapter> = replacement_adapter;
    assert!(Arc::ptr_eq(&active.adapter, &expected));

    runtime.stop().await;
    assert_eq!(
        next(&mut observed).await,
        Event::PollCancelled(replacement.id)
    );
    assert_eq!(next(&mut observed).await, Event::Disconnect(replacement.id));
    assert!(!runtime.is_active(CHANNEL));
    assert!(!polling.is_polling(CHANNEL));
    Ok(())
}

fn envelope() -> InboundMessage {
    InboundMessage {
        content: "fixture message".into(),
        content_type: "text".into(),
        platform_message_id: Some("message-1".into()),
        platform_thread_id: None,
        platform_destination: "fixture-destination".into(),
        sender: None,
        attachments: Vec::new(),
        metadata: Default::default(),
    }
}

#[tokio::test(start_paused = true)]
async fn verified_poll_keeps_the_selected_channel() {
    let (events, mut observed) = mpsc::unbounded_channel();
    let prior = Uuid::new_v4();
    let replacement = Uuid::new_v4();
    let sink = Arc::new(IdentitySink {
        current: Mutex::new(prior),
        events: events.clone(),
    });
    let polling = PollingManager::new(sink.clone(), Duration::from_secs(1), RetryPolicy::default());
    let create_adapter = |id| {
        Arc::new(ProbeAdapter::new(
            id,
            &events,
            PollResponse::Delivery {
                release: Notify::new(),
                messages: Mutex::new(vec![envelope()]),
            },
        ))
    };
    let prior_adapter = create_adapter(prior);
    assert!(polling.start_verified_polling(CHANNEL, prior, prior_adapter.clone(), None));
    assert_eq!(next(&mut observed).await, Event::Poll(prior));
    *sink.current.lock().expect("fixture identity") = replacement;
    prior_adapter.release_delivery();
    let stale_batch = next(&mut observed).await;
    polling.stop_polling(CHANNEL).await;
    assert_eq!(
        stale_batch,
        Event::Batch(Some(prior)),
        "the old poll must retain its selected UUID"
    );
    assert!(
        observed.try_recv().is_err(),
        "a rejected stale batch must not be acknowledged"
    );

    let replacement_adapter = create_adapter(replacement);
    assert!(polling.start_verified_polling(
        CHANNEL,
        replacement,
        replacement_adapter.clone(),
        None
    ));
    assert_eq!(next(&mut observed).await, Event::Poll(replacement));
    replacement_adapter.release_delivery();
    assert_eq!(next(&mut observed).await, Event::Batch(Some(replacement)));
    assert_eq!(next(&mut observed).await, Event::Acknowledge(replacement));
    assert_eq!(next(&mut observed).await, Event::Poll(replacement));
    *sink.current.lock().expect("fixture identity") = prior;
    replacement_adapter.release_delivery();
    assert_eq!(next(&mut observed).await, Event::Idle(Some(replacement)));
    polling.stop_polling(CHANNEL).await;
    assert!(
        observed.try_recv().is_err(),
        "stale idle must not fall back to name-only drain"
    );

    let home = tempfile::tempdir().expect("fixture home");
    let files_home = home.path().join("files");
    make_files_home(&files_home).expect("fixture attachment root");
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let store = ChannelLookup::new(channel(replacement, CHANNEL));
    let live_sink =
        HubInboundSink::new(store.clone(), Arc::new(EmptyChannels), config, &files_home)
            .expect("real inbound sink");
    assert!(
        live_sink
            .handle_verified_inbound(CHANNEL, prior, vec![envelope()])
            .await
            .is_err()
    );
    assert_eq!(store.reads.load(Ordering::Relaxed), 1);
    assert!(live_sink.idle_verified(CHANNEL, prior).await.is_err());
    assert_eq!(
        store.reads.load(Ordering::Relaxed),
        2,
        "verified idle must check the live UUID in the actual sink"
    );
}

#[tokio::test]
async fn a_late_verified_poll_never_stores_under_the_reused_channel_name() -> Result<()> {
    let database = crate::fixture_database::ready_database().context("isolated A8 hub")?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-comms-channel-reuse-test".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?);
    let home = tempfile::tempdir()?;
    let files = home.path().join("files");
    make_files_home(&files)?;
    let original = channel(Uuid::new_v4(), CHANNEL);
    let replacement = channel(Uuid::new_v4(), CHANNEL);
    let insert = "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
                  VALUES ($1, $2, $3, true, '{}'::jsonb)";
    let db = pool.get().await?;
    db.execute(insert, &[&original.id, &original.channel_type, &CHANNEL])
        .await?;

    let (events, mut observed) = mpsc::unbounded_channel();
    let adapter = |id, message_id: &str| {
        Arc::new(ProbeAdapter::new(
            id,
            &events,
            PollResponse::Delivery {
                release: Notify::new(),
                messages: Mutex::new(vec![InboundMessage {
                    platform_message_id: Some(message_id.into()),
                    ..envelope()
                }]),
            },
        ))
    };
    let old_adapter = adapter(original.id, "late-original");
    let new_adapter = adapter(replacement.id, "fresh-replacement");
    let factory = QueueFactory(Mutex::new(VecDeque::from([
        old_adapter.clone() as Arc<dyn ChannelAdapter>,
        new_adapter.clone() as Arc<dyn ChannelAdapter>,
    ])));
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let activation = CommsActivation::compose(
        true,
        &files,
        config,
        NativeCommsInputs {
            machine_id: Uuid::new_v4(),
            secrets: Arc::new(SecretStore::new(pool.clone(), home.path().to_owned())),
            pool: pool.clone(),
            adapters: Arc::new(factory),
            actions: CommsActions::Supplied(ChannelLookup::new(replacement.clone())),
        },
    )
    .map_err(|error| anyhow::anyhow!(error))?
    .context("native communications owner")?;
    activation.runtime().activate(&original).await?;
    assert_eq!(next(&mut observed).await, Event::Connect(original.id));
    assert_eq!(next(&mut observed).await, Event::Poll(original.id));

    let updated = db
        .execute(
            "UPDATE comms_channels SET name = $1 WHERE id = $2",
            &[&"renamed-activation-test", &original.id],
        )
        .await?;
    assert_eq!(updated, 1);
    db.execute(
        insert,
        &[&replacement.id, &replacement.channel_type, &CHANNEL],
    )
    .await?;
    old_adapter.release_delivery();
    let following = timeout(Duration::from_secs(10), observed.recv())
        .await?
        .context("the old poll attempted the verified delivery and retried")?;
    assert_eq!(
        following,
        Event::Poll(original.id),
        "no stale acknowledgement"
    );

    activation.runtime().activate(&replacement).await?;
    assert_eq!(next(&mut observed).await, Event::Connect(replacement.id));
    assert_eq!(next(&mut observed).await, Event::Disconnect(original.id));
    assert_eq!(next(&mut observed).await, Event::Poll(replacement.id));
    new_adapter.release_delivery();
    assert_eq!(
        next(&mut observed).await,
        Event::Acknowledge(replacement.id)
    );
    activation.runtime().stop().await;

    let rows = db
        .query(
            "SELECT channel_id, platform_message_id FROM comms_messages \
             WHERE channel_id IN ($1, $2)",
            &[&original.id, &replacement.id],
        )
        .await?;
    let stored: Vec<(Uuid, String)> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    assert_eq!(stored, vec![(replacement.id, "fresh-replacement".into())]);
    Ok(())
}

#[tokio::test]
async fn native_owner_requires_the_configured_root() -> Result<(), SinkError> {
    let home = tempfile::tempdir()?;
    let root = home.path().join("configured-attachment-root");
    make_files_home(&root)?;
    let invalid = home.path().join("not-a-directory");
    std::fs::write(&invalid, b"fixture")?;
    let id = Uuid::new_v4();
    let (events, mut observed) = mpsc::unbounded_channel();
    let store = ChannelLookup::new(channel(id, CHANNEL));
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let channels = Arc::new(ChannelRuntime::new(
        unused_pool()?,
        Arc::new(QueueFactory(Mutex::new(VecDeque::from([
            Arc::new(ProbeAdapter::new(
                id,
                &events,
                PollResponse::WaitForCancellation,
            )) as Arc<dyn ChannelAdapter>,
        ])))),
        Arc::new(NoSecrets),
        RetryPolicy::default(),
        Arc::new(PollingManager::new(
            Arc::new(IdentitySink {
                current: Mutex::new(id),
                events,
            }),
            Duration::from_secs(30),
            RetryPolicy::default(),
        )),
    ));
    let prepare = |owner, files: &Path| {
        CommsActivation::prepare(
            owner,
            files,
            store.clone(),
            channels.clone(),
            config.clone(),
        )
    };

    assert!(prepare(false, &invalid)?.is_none());
    assert!(
        observed.try_recv().is_err(),
        "disabled ownership started adapter work"
    );
    let prepared = prepare(true, &root)?;
    assert!(
        prepared.is_some(),
        "native preparation must accept the configured directory"
    );
    let prepared = prepared.expect("prepared native owner");
    assert!(
        prepared
            .inbound()
            .handle_verified_inbound(CHANNEL, Uuid::new_v4(), vec![envelope()])
            .await
            .is_err()
    );
    assert_eq!(
        store.reads.load(Ordering::Relaxed),
        1,
        "the configured root must produce an actual HubInboundSink"
    );
    assert!(prepare(true, &invalid).is_err());
    assert!(
        observed.try_recv().is_err(),
        "invalid root or dormant preparation started adapter work"
    );
    assert!(channels.active_channels().is_empty());

    let compose = |owner, files: &Path| {
        let pool = unused_pool()?;
        CommsActivation::compose(
            owner,
            files,
            config.clone(),
            NativeCommsInputs {
                machine_id: Uuid::new_v4(),
                secrets: Arc::new(SecretStore::new(pool.clone(), home.path().to_owned())),
                pool,
                adapters: Arc::new(QueueFactory(Mutex::default())),
                actions: CommsActions::Supplied(store.clone()),
            },
        )
    };
    assert!(compose(false, &invalid)?.is_none());
    let composed = compose(true, &root)?.expect("composed native owner");
    assert!(composed.runtime().active_channels().is_empty());
    assert!(compose(true, &invalid).is_err());
    Ok(())
}
