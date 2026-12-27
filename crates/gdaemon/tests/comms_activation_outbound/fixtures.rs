//! An isolated hub, fake channels and a recording event port for the native send owner.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::attachment_send::{AttachmentOutcome, AttachmentSend, AttachmentSendRequest};
use gobby_comms::inbound::files::AttachmentRoot;
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::outbound::OutboundFile;
use gobby_comms::rate_limiter::{DEFAULT_BURST, DEFAULT_RATE_PER_MINUTE, TokenBucketRateLimiter};
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::send::{CommsSend, SendError, SendOutcome, SendRequest};
use gobby_comms::threads::{MAX_THREADS, ThreadMap};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{FenceCapture, Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::comms_activation::attachment_delivery::{
    AttachmentDelivery, DeliveryParts, DeliverySend,
};
use gobby_daemon::comms_activation::outbound::{
    EventCall, NativeSend, NativeSendParts, OutboundEvents,
};
use gobby_test_support::database::RunDatabase;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

pub(super) const WAIT: Duration = Duration::from_secs(5);
pub(super) const BYTES: &[u8] = b"synthetic file";
pub(super) const CONTENT: &str = "synthetic outbound content";
const DEPLOYMENT: &str = "a8-lease-fixture";

/// What the caller sends. Text and proactive sends answer through `CommsSend`, files through
/// `AttachmentSend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Text,
    File,
    Proactive,
}

/// An answer in one shape for every kind, with the attachment object of a file send.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Answer {
    pub(super) outcome: Result<SendOutcome, SendError>,
    pub(super) attachment: Option<Map<String, Value>>,
}

impl Answer {
    fn of_file(answer: Result<AttachmentOutcome, SendError>) -> Self {
        let (outcome, attachment) = match answer {
            Ok(AttachmentOutcome::Sent {
                message,
                attachment,
            }) => (Ok(SendOutcome::Sent(message)), Some(attachment)),
            Ok(AttachmentOutcome::Failed {
                message,
                attachment,
                error,
            }) => (Ok(SendOutcome::Failed { message, error }), Some(attachment)),
            Ok(AttachmentOutcome::NotFound(text)) => (Ok(SendOutcome::NotFound(text)), None),
            Ok(AttachmentOutcome::Invalid { error, error_type }) => {
                (Ok(SendOutcome::Invalid { error, error_type }), None)
            }
            Err(error) => (Err(error), None),
        };
        Self {
            outcome,
            attachment,
        }
    }

    /// The message object of a sent or failed answer, or null.
    pub(super) fn message(&self) -> Value {
        match &self.outcome {
            Ok(SendOutcome::Sent(message) | SendOutcome::Failed { message, .. }) => {
                Value::Object(message.clone())
            }
            _ => Value::Null,
        }
    }

    pub(super) fn is_sent(&self) -> bool {
        matches!(self.outcome, Ok(SendOutcome::Sent(_)))
    }
}

/// A fake platform. Without a scripted answer, each send gets its own platform id.
#[derive(Default)]
pub(super) struct Peer {
    pub(super) calls: Mutex<Vec<(OutboundMessage, Option<Vec<u8>>)>>,
    pub(super) answers: Mutex<VecDeque<Result<Option<String>, AdapterError>>>,
    gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

impl Peer {
    /// Stops the next send inside the adapter: the first handle says it arrived, the second
    /// lets it go on.
    pub(super) fn hold(&self) -> (Arc<Notify>, Arc<Notify>) {
        let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *self.gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    pub(super) fn script(&self, answer: Result<Option<String>, AdapterError>) {
        self.answers.lock().unwrap().push_back(answer);
    }

    pub(super) fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    pub(super) fn last(&self) -> Result<OutboundMessage> {
        let calls = self.calls.lock().unwrap();
        let (message, _) = calls.last().context("the adapter was not called")?;
        Ok(message.clone())
    }

    fn take(
        &self,
        message: &OutboundMessage,
        bytes: Option<&[u8]>,
    ) -> AdapterCall<'_, Option<String>> {
        let call = (message.clone(), bytes.map(<[u8]>::to_vec));
        Box::pin(async move {
            let count = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(call);
                calls.len()
            };
            let gate = self.gate.lock().unwrap().take();
            if let Some((entered, resume)) = gate {
                entered.notify_one();
                resume.notified().await;
            }
            let scripted = self.answers.lock().unwrap().pop_front();
            scripted.unwrap_or_else(|| Ok(Some(format!("peer-{count}"))))
        })
    }
}

impl ChannelAdapter for Peer {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(&'a self, _: &'a ChannelConfig, _: &'a dyn SecretLookup) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        self.take(message, None)
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        self.take(message, Some(bytes))
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}

/// Connected channels by name.
#[derive(Default)]
pub(super) struct Channels(pub(super) Mutex<HashMap<String, ActiveChannel>>);

impl Channels {
    pub(super) fn put(&self, config: &ChannelConfig, adapter: Arc<Peer>) {
        let active = ActiveChannel {
            config: config.clone(),
            adapter,
        };
        self.0.lock().unwrap().insert(config.name.clone(), active);
    }
}

impl ActiveChannels for Channels {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel> {
        self.0.lock().unwrap().get(name).cloned()
    }

    fn active_channels(&self) -> Vec<ActiveChannel> {
        self.0.lock().unwrap().values().cloned().collect()
    }
}

/// One heard event: its name, the message status it carried, and the stored row's status at
/// that moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Heard {
    pub(super) name: &'static str,
    pub(super) message: Uuid,
    pub(super) status: String,
    pub(super) stored: String,
}

pub(super) struct Events {
    pool: Arc<Pool>,
    heard: Mutex<Vec<Heard>>,
    pub(super) broken: Mutex<bool>,
}

impl Events {
    pub(super) fn drain(&self) -> Vec<Heard> {
        std::mem::take(&mut self.heard.lock().unwrap())
    }

    fn hear<'a>(&'a self, name: &'static str, message: &'a CommsMessage) -> EventCall<'a> {
        Box::pin(async move {
            let stored = self
                .pool
                .get()
                .await?
                .query_one(
                    "SELECT status FROM comms_messages WHERE id = $1",
                    &[&message.id],
                )
                .await?
                .get(0);
            self.heard.lock().unwrap().push(Heard {
                name,
                message: message.id,
                status: message.status.clone(),
                stored,
            });
            if *self.broken.lock().unwrap() {
                return Err("synthetic port failure".into());
            }
            Ok(())
        })
    }
}

impl OutboundEvents for Events {
    fn message_sent<'a>(&'a self, message: &'a CommsMessage) -> EventCall<'a> {
        self.hear("message_sent", message)
    }

    fn attachment_sent<'a>(
        &'a self,
        message: &'a CommsMessage,
        _: &'a OutboundFile,
    ) -> EventCall<'a> {
        self.hear("attachment_sent", message)
    }
}

pub(super) struct Rig {
    pub(super) channels: Arc<Channels>,
    pub(super) peer: Arc<Peer>,
    pub(super) limiter: Arc<TokenBucketRateLimiter>,
    pub(super) threads: Arc<Mutex<ThreadMap>>,
    pub(super) events: Arc<Events>,
    pub(super) config: watch::Sender<ConfigEpoch>,
    pub(super) session: Uuid,
    pub(super) pool: Arc<Pool>,
    pub(super) sender: NativeSend,
    files: Arc<DeliverySend>,
    home: tempfile::TempDir,
    database: RunDatabase,
}

/// Raises the stored epoch, which supersedes the lease the pool is armed for.
pub(super) async fn supersede(pool: &Pool, epoch: i64) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime \
             (deployment_token, fencing_epoch, grant_signing_secret) \
             VALUES ($1, $2, 'synthetic') \
             ON CONFLICT (deployment_token) DO UPDATE SET fencing_epoch = $2",
            &[&DEPLOYMENT, &epoch],
        )
        .await?;
    Ok(())
}

/// The daemon takes the lease at `epoch`: it is stored, and the pool is armed for it.
pub(super) async fn take_lease(pool: &Pool, epoch: i64) -> Result<()> {
    supersede(pool, epoch).await?;
    pool.rebind_fence(WriteFence::new(DEPLOYMENT, epoch));
    Ok(())
}

pub(super) fn epoch(rate: u32, burst: u32) -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            (
                "communications.channel_defaults.rate_limit_per_minute".into(),
                json!(rate),
            ),
            ("communications.channel_defaults.burst".into(), json!(burst)),
        ])),
    }
}

impl Rig {
    /// A rig whose rate limiter waits at most `max_wait`.
    pub(super) async fn open(max_wait: Duration) -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated A8 hub")?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-comms-outbound-test".into(),
                acquire_timeout: WAIT,
            },
        )?);
        let home = tempfile::tempdir()?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(home.path().join("comms_attachments"))?;
        let [owner, machine, project, session] = std::array::from_fn(|_| Uuid::new_v4());
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{owner}', '{owner}@fixture.test', 'Fixture', 'x'); \
                 INSERT INTO machines (id, hostname, owner_user_id) \
                 VALUES ('{machine}', '{machine}', '{owner}'); \
                 INSERT INTO projects (id, name) VALUES ('{project}', 'a8-{project}'); \
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) \
                 VALUES ('{session}', '{session}', '{machine}', 'comms', '{project}', 'active');"
            ))
            .await?;
        let (config, receiver) = watch::channel(epoch(DEFAULT_RATE_PER_MINUTE, DEFAULT_BURST));
        let limiter = Arc::new(TokenBucketRateLimiter::new(
            DEFAULT_RATE_PER_MINUTE,
            DEFAULT_BURST,
            max_wait,
        )?);
        let channels = Arc::new(Channels::default());
        let threads = Arc::new(Mutex::new(ThreadMap::new(MAX_THREADS)));
        let events = Arc::new(Events {
            pool: pool.clone(),
            heard: Mutex::default(),
            broken: Mutex::default(),
        });
        let sender = NativeSend::new(NativeSendParts {
            pool: pool.clone(),
            machine_id: machine,
            channels: channels.clone(),
            config: receiver.clone(),
            limiter: limiter.clone(),
            threads: threads.clone(),
            events: events.clone(),
        });
        let root = home.path().canonicalize()?;
        let delivery = AttachmentDelivery::with_sender(
            DeliveryParts {
                pool: pool.clone(),
                channels: channels.clone(),
                files: Arc::new(AttachmentRoot::open(&root).context("open the attachment root")?),
                config: receiver,
                machine_id: machine.to_string(),
            },
            sender.clone(),
        );
        Ok(Self {
            channels,
            peer: Arc::default(),
            limiter,
            threads,
            events,
            config,
            session,
            pool,
            sender,
            files: Arc::new(DeliverySend::new(Arc::new(delivery))),
            home,
            database,
        })
    }

    /// Stores a channel and connects it to the rig's peer.
    pub(super) async fn channel(
        &self,
        name: &str,
        channel_type: &str,
        config: Value,
    ) -> Result<ChannelConfig> {
        let Value::Object(config_json) = config else {
            bail!("channel config must be a JSON object");
        };
        let channel = ChannelConfig {
            id: Uuid::new_v4(),
            name: name.into(),
            channel_type: channel_type.into(),
            enabled: true,
            config_json,
            webhook_secret: None,
        };
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &channel.id,
                    &channel.channel_type,
                    &channel.name,
                    &channel.enabled,
                    &Value::Object(channel.config_json.clone()),
                ],
            )
            .await?;
        self.channels.put(&channel, self.peer.clone());
        Ok(channel)
    }

    /// Starts a send in its own task, so a test can watch it or drop its caller. A proactive
    /// send takes only the destination from `metadata`.
    pub(super) fn start(
        &self,
        kind: Kind,
        channel: &str,
        session: Option<String>,
        metadata: Value,
    ) -> JoinHandle<Answer> {
        let (sender, files) = (self.sender.clone(), self.files.clone());
        let channel_name = channel.to_owned();
        let destination = metadata["platform_destination"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let metadata = metadata.as_object().cloned();
        tokio::spawn(FenceCapture::carry(async move {
            let request = match kind {
                Kind::File => {
                    let request = AttachmentSendRequest {
                        channel_name,
                        bytes: BYTES.to_vec(),
                        source_name: "note.txt".into(),
                        filename: None,
                        content_type: "text/plain".into(),
                        caption: CONTENT.into(),
                        session_id: session,
                        metadata,
                    };
                    return Answer::of_file(files.send_attachment(&request).await);
                }
                Kind::Text => SendRequest::Message {
                    channel_name,
                    content: CONTENT.into(),
                    session_id: session,
                    metadata,
                    callback_project_id: None,
                },
                Kind::Proactive => SendRequest::Proactive {
                    channel_name,
                    conversation_id: destination,
                    content: CONTENT.into(),
                    content_type: "adaptive_card".into(),
                },
            };
            Answer {
                outcome: sender.send(&request).await,
                attachment: None,
            }
        }))
    }

    pub(super) async fn supersede(&self, epoch: i64) -> Result<()> {
        supersede(&self.pool, epoch).await
    }

    pub(super) async fn take_lease(&self, epoch: i64) -> Result<()> {
        take_lease(&self.pool, epoch).await
    }

    pub(super) async fn send(&self, kind: Kind, channel: &str, metadata: Value) -> Result<Answer> {
        Ok(self.start(kind, channel, None, metadata).await?)
    }

    pub(super) fn attachment_root_is_empty(&self) -> Result<bool> {
        let mut entries = self.home.path().join("comms_attachments").read_dir()?;
        Ok(entries.next().transpose()?.is_none())
    }

    /// The outbound rows of a channel, oldest first.
    pub(super) async fn messages(&self, channel: &ChannelConfig) -> Result<Vec<Value>> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT to_jsonb(m) FROM comms_messages m \
                 WHERE channel_id = $1 AND direction = 'outbound' ORDER BY created_at, id",
                &[&channel.id],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    /// The channel's only outbound row.
    pub(super) async fn message(&self, channel: &ChannelConfig) -> Result<Value> {
        let mut rows = self.messages(channel).await?;
        match (rows.pop(), rows.is_empty()) {
            (Some(row), true) => Ok(row),
            (None, _) => bail!("no message row"),
            _ => bail!("more than one message row"),
        }
    }

    /// The attachment rows of a channel's messages.
    pub(super) async fn attachments(&self, channel: &ChannelConfig) -> Result<Vec<Value>> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT to_jsonb(a) FROM comms_attachments a \
                 JOIN comms_messages m ON m.id = a.message_id WHERE m.channel_id = $1",
                &[&channel.id],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    /// Waits until the channel's only row has `status`. A send that ends first without that
    /// row is reported at once.
    pub(super) async fn until(
        &self,
        channel: &ChannelConfig,
        status: &str,
        send: Option<&JoinHandle<Answer>>,
    ) -> Result<Value> {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let ended = send.is_some_and(JoinHandle::is_finished);
            let row = self.message(channel).await;
            if let Ok(row) = &row
                && row["status"] == status
            {
                return Ok(row.clone());
            }
            if ended || tokio::time::Instant::now() > deadline {
                let found = row.map_or_else(|error| error.to_string(), |row| row.to_string());
                bail!("no {status} row: {found}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(super) async fn execute(&self, sql: &str) -> Result<()> {
        Ok(self.pool.get().await?.batch_execute(sql).await?)
    }

    /// A schema change, which the pool's own role may not make.
    pub(super) async fn change_schema(&self, sql: &'static str) -> Result<()> {
        let url = self.database.url().to_owned();
        tokio::task::spawn_blocking(move || {
            let mut client = gobby_core::postgres::connect_readwrite_without_grant(&url)?;
            client.batch_execute(sql)?;
            Ok(())
        })
        .await?
    }
}

/// Waits until a send is inside the adapter; a send that ends first is an error.
pub(super) async fn reached(send: &mut JoinHandle<Answer>, entered: &Notify) -> Result<()> {
    tokio::select! {
        () = entered.notified() => Ok(()),
        answer = send => bail!("the send ended before the adapter call: {:?}", answer?.outcome),
        () = tokio::time::sleep(WAIT) => bail!("the send never reached the adapter"),
    }
}

struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Captures the tracing of this thread, which runs every task of a current-thread runtime.
pub(super) struct Logs(Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard);

impl Logs {
    pub(super) fn capture() -> Self {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || LogBuffer(writer.clone()))
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::trace!("a8 capture armed");
        Self(buffer, guard)
    }

    /// Ends the capture; it must have heard the control event.
    pub(super) fn finish(self) -> Result<String> {
        drop(self.1);
        let text = String::from_utf8(self.0.lock().unwrap().clone())?;
        assert!(text.contains("a8 capture armed"), "the capture was live");
        Ok(text)
    }
}
