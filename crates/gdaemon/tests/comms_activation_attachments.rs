//! A4 witnesses for native attachment delivery (`comms_activation::attachment_delivery`):
//! download and resend of a stored inbound attachment, and the shared send of a caller-named
//! file, each over admitted bytes only.
//!
//! Inbound rows come from the real sink path of a composed owner on an isolated hub. Every row
//! runs its composed good case first, so each refusal below states its adapter call delta from
//! a known count: an admission refusal calls the adapter 0 times and writes no row, and a
//! provider refusal calls it exactly once and leaves a failed message and its attachment row.

#[path = "comms_activation_attachments/operator_reports.rs"]
mod operator_reports;
mod recorded_sends;

#[path = "../../gcomms/tests/common/fake_http.rs"]
mod fake_http;

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::attachment_send::ATTACHMENT_CAP_KEY;
use gobby_comms::attachment_send::operator::{
    DAEMON_RUN_REFUSED, DirectoryCall, InstalledAgent, OperatorDirectory, OperatorIdentity,
};
use gobby_comms::attachment_send::roots::AttachmentScope;
use gobby_comms::attachment_send::tools::SendAttachmentTools;
use gobby_comms::discord::DiscordAdapter;
use gobby_comms::inbound::files::{AttachmentRoot, StoredInboundAttachment};
use gobby_comms::inbound::{
    AppliedQuestion, InboundCall, InboundComms, InboundIdentity, OperatorQuestionClaim,
    OperatorQuestionFeedback, OperatorTarget, QuestionRoute,
};
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::{ActiveChannel, ActiveChannels, AdapterFactory};
use gobby_comms::slack::SlackAdapter;
use gobby_comms::sms::SmsAdapter;
use gobby_comms::store::StoreError;
use gobby_comms::teams::TeamsAdapter;
use gobby_comms::telegram_actions::{ActionSession, OperatorConversation};
use gobby_comms::telegram_adapter::{ChannelConfigWriter, TelegramAdapter};
use gobby_comms::telegram_decisions::{EditError, StoredEdit};
use gobby_comms::webhook_ingress::{BASE_URL_KEY, VerifiedTeamsDelivery};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::comms_activation::attachment_delivery::{
    AttachmentDelivery, DeliveryError, DeliveryParts, DeliverySend, Destination,
};
use gobby_daemon::comms_activation::{CommsActions, CommsActivation, NativeCommsInputs};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::RunDatabase;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use uuid::Uuid;

use self::fake_http::{FakeHttp, Reply};

const COMPOSED: &str = "attachment delivery port is composed";
const FOLDER_MARKER: &str = "A4-FOLDER-MARKER";
const NAME_MARKER: &str = "A4-NAME-MARKER";
const PROVIDER_MARKER: &str = "A4-PROVIDER-MARKER";
const CAP: u64 = 64;
const SERVER: &str = "gobby-communications";
const SEND: &str = "send_attachment";
const OPERATOR: &str = "send_operator_attachment";
const NOT_A_FILE: &str = "Attachment path is not a file";
const OUTSIDE: &str = "Attachment path is outside the workspace";
const DEST_A: &str = "dest-a";
const DEST_B: &str = "dest-b";
const OPERATOR_CHANNEL: &str = "a4-operator";
const OPERATOR_CHAT: &str = "700001";
const TELEGRAM_TOKEN: &str = "123:a4-fixture-token";
const TEAMS_SERVICE: &str = "https://smba.trafficmanager.net/amer/";
const SLACK_COMPLETION: &str =
    r#"{"ok":true,"files":[{"id":"F123456","shares":{"public":{"C12345":[{"ts":"111.222"}]}}}]}"#;

/// The file's one adapter. It records the bytes of every send it is handed, can refuse its
/// next send with a set provider text, can act during its next send, and serves scripted
/// inbound files. Built by [`TestAdapter::wrapping`], its send removes the source name and
/// then hands the call to a production adapter (T2); every other method delegates. A handle
/// made by [`TestAdapter::on`] shares every record and script with its source and tags each
/// send with the channel it is connected as, so a row can prove which channel delivered.
#[derive(Default)]
struct TestAdapter {
    wrapped: Option<(Arc<dyn ChannelAdapter>, PathBuf)>,
    channel: String,
    shared: Arc<Shared>,
}

/// The records and scripts every handle of one [`TestAdapter`] shares.
#[derive(Default)]
struct Shared {
    sent: Mutex<Vec<(String, String, Vec<u8>)>>,
    /// The metadata of the latest attachment send.
    metadata: Mutex<Map<String, Value>>,
    refuse: Mutex<Option<String>>,
    during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    fetches: Mutex<VecDeque<Vec<u8>>>,
}

impl TestAdapter {
    fn wrapping(inner: Arc<dyn ChannelAdapter>, source: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            wrapped: Some((inner, source)),
            ..Self::default()
        })
    }

    /// A handle connected as `channel`, sharing this adapter's records and scripts.
    fn on(&self, channel: &str) -> Arc<Self> {
        Arc::new(Self {
            wrapped: self.wrapped.clone(),
            channel: channel.to_owned(),
            shared: self.shared.clone(),
        })
    }

    /// Each send as its destination and the bytes it was handed.
    fn sent(&self) -> Vec<(String, Vec<u8>)> {
        let sent = self.shared.sent.lock().unwrap();
        sent.iter()
            .map(|(_, destination, bytes)| (destination.clone(), bytes.clone()))
            .collect()
    }

    /// The channel each send was handed through, in order.
    fn sent_on(&self) -> Vec<String> {
        let sent = self.shared.sent.lock().unwrap();
        sent.iter().map(|(channel, _, _)| channel.clone()).collect()
    }

    fn refuse_next(&self, text: &str) {
        *self.shared.refuse.lock().unwrap() = Some(text.to_owned());
    }

    fn during_next(&self, act: impl FnOnce() + Send + 'static) {
        *self.shared.during.lock().unwrap() = Some(Box::new(act));
    }

    fn serve(&self, bytes: &[u8]) {
        self.shared
            .fetches
            .lock()
            .unwrap()
            .push_back(bytes.to_vec());
    }
}

impl ChannelAdapter for TestAdapter {
    fn supports_webhooks(&self) -> bool {
        self.wrapped
            .as_ref()
            .is_some_and(|(inner, _)| inner.supports_webhooks())
    }

    fn supports_polling(&self) -> bool {
        self.wrapped
            .as_ref()
            .is_some_and(|(inner, _)| inner.supports_polling())
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        match &self.wrapped {
            Some((inner, _)) => inner.connect(channel, secrets),
            None => Box::pin(async { Ok(()) }),
        }
    }

    fn connect_native<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        match &self.wrapped {
            Some((inner, _)) => inner.connect_native(channel, secrets),
            None => Box::pin(async { Ok(()) }),
        }
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        match &self.wrapped {
            Some((inner, _)) => inner.disconnect(),
            None => Box::pin(async { Ok(()) }),
        }
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        match &self.wrapped {
            Some((inner, _)) => inner.inbound(delivery),
            None => Box::pin(async { Ok(Vec::new()) }),
        }
    }

    fn inbound_verified_teams<'a>(
        &'a self,
        delivery: VerifiedTeamsDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        match &self.wrapped {
            Some((inner, _)) => inner.inbound_verified_teams(delivery),
            None => Box::pin(async { Ok(Vec::new()) }),
        }
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        match &self.wrapped {
            Some((inner, _)) => inner.acknowledge(stored),
            None => Box::pin(async { Ok(()) }),
        }
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        match &self.wrapped {
            Some((inner, _)) => inner.outbound(message),
            None => Box::pin(async { Err(AdapterError::Unsupported) }),
        }
    }

    fn edit_stored<'a>(&'a self, edit: StoredEdit<'a>) -> BoxFut<'a, Result<(), EditError>> {
        match &self.wrapped {
            Some((inner, _)) => inner.edit_stored(edit),
            None => Box::pin(async { Err(EditError::NotApplied("unsupported".into())) }),
        }
    }

    // GREEN changes `payload: &'a Path` to `payload: &'a [u8]` and the recording line below
    // to `payload.to_vec()`; nothing else in this file changes.
    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        payload: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        let received = payload.to_vec();
        let destination = message.platform_destination.clone();
        let channel = self.channel.clone();
        let record = (channel, destination, received);
        self.shared.sent.lock().unwrap().push(record);
        *self.shared.metadata.lock().unwrap() = message.metadata.clone();
        if let Some((inner, source)) = &self.wrapped {
            std::fs::remove_file(source).expect("the shim removes the admitted source name");
            assert!(
                !source.exists(),
                "the source name is gone before any request"
            );
            return inner.send_attachment(message, attachment, payload);
        }
        let act = self.shared.during.lock().unwrap().take();
        if let Some(act) = act {
            act();
        }
        let refused = self.shared.refuse.lock().unwrap().take();
        Box::pin(async move {
            match refused {
                Some(text) => Err(AdapterError::Platform(text)),
                None => Ok(Some("a4-sent".into())),
            }
        })
    }

    fn fetch_attachment<'a>(
        &'a self,
        attachment: &'a InboundAttachment,
        into: &'a Path,
        max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        if let Some((inner, _)) = &self.wrapped {
            return inner.fetch_attachment(attachment, into, max_bytes);
        }
        let bytes = self.shared.fetches.lock().unwrap().pop_front();
        Box::pin(async move {
            let bytes = bytes.expect("a scripted inbound file");
            std::fs::write(into, &bytes).expect("write the scripted inbound file");
            Ok(FetchedAttachment {
                filename: attachment.filename.clone().unwrap_or_default(),
                content_type: "application/octet-stream".into(),
                size_bytes: bytes.len() as u64,
                platform_path: attachment.platform_file_id.clone(),
            })
        })
    }
}

/// The composed owner's adapter source: the fixture adapter for every channel type.
struct OneAdapter(Arc<TestAdapter>);

impl AdapterFactory for OneAdapter {
    fn adapter(&self, _: &str) -> Option<Arc<dyn ChannelAdapter>> {
        Some(self.0.clone())
    }
}

/// The delivery's connected channels by name.
#[derive(Default)]
struct Channels(Mutex<HashMap<String, ActiveChannel>>);

impl ActiveChannels for Channels {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel> {
        self.0.lock().unwrap().get(name).cloned()
    }

    fn active_channels(&self) -> Vec<ActiveChannel> {
        self.0.lock().unwrap().values().cloned().collect()
    }
}

/// The inbound action port. The composed hub store owns storage; a plain inbound with an
/// attachment on a non-Telegram channel reaches only the two dispatch calls answered here.
struct Actions;

impl InboundComms for Actions {
    fn channel<'a>(&'a self, _: &'a str) -> InboundCall<'a, Option<ChannelConfig>> {
        unreachable!("the composed store owns channel lookup")
    }
    fn bind_first_sender<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        unreachable!("no Telegram first contact")
    }
    fn message_by_key<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        unreachable!("the composed store owns message lookup")
    }
    fn outbound_reply<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        unreachable!("no Telegram reply route")
    }
    fn identity<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<InboundIdentity>> {
        unreachable!("the fixture inbound has no sender")
    }
    fn upsert_identity(&self, _: InboundIdentity, _: bool) -> InboundCall<'_, Uuid> {
        unreachable!("the fixture inbound has no sender")
    }
    fn session(&self, _: Uuid) -> InboundCall<'_, Option<ActionSession>> {
        unreachable!("the fixture inbound has no session")
    }
    fn register_session<'a>(&'a self, _: &'a str) -> InboundCall<'a, Uuid> {
        unreachable!("session creation is off")
    }
    fn attached_session<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<Uuid>> {
        unreachable!("no Telegram conversation route")
    }
    fn track_thread<'a>(&'a self, _: Uuid, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        unreachable!("the fixture inbound has no thread")
    }
    fn insert<'a>(
        &'a self,
        _: &'a CommsMessage,
        _: &'a [StoredInboundAttachment],
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        unreachable!("the composed store owns message inserts")
    }
    fn settle_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        unreachable!("no callback")
    }
    fn accept_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        unreachable!("no callback")
    }
    fn handle_session_action<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn emit_message_received<'a>(&'a self, _: &'a CommsMessage) -> InboundCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn operator_conversation<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        unreachable!("no operator channel")
    }
    fn reconcile_operator_target<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
    ) -> InboundCall<'a, OperatorTarget> {
        unreachable!("no operator channel")
    }

    fn claim_offline_notice<'a>(&'a self, _: Uuid, _: &'a str, _: Uuid) -> InboundCall<'a, bool> {
        unreachable!("no offline operator target")
    }
    fn recover_operator_messages(&self, _: Uuid) -> InboundCall<'_, Vec<CommsMessage>> {
        unreachable!("no operator channel")
    }
    fn get_message(&self, _: Uuid) -> InboundCall<'_, Option<CommsMessage>> {
        unreachable!("the composed store owns message lookup")
    }
    fn handle_operator_action<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        unreachable!("no operator channel")
    }
    fn classify_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, QuestionRoute> {
        unreachable!("no operator question")
    }
    fn claim_operator_question<'a>(
        &'a self,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool> {
        unreachable!("no operator question")
    }
    fn apply_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion> {
        unreachable!("no operator question")
    }
    fn complete_operator_message(&self, _: Uuid, _: Uuid) -> InboundCall<'_, ()> {
        unreachable!("no operator question")
    }
    fn operator_question_feedback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
        _: Option<&'a str>,
        _: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()> {
        unreachable!("no operator question")
    }
}

/// An operator directory that admits the seat on [`OPERATOR_CHANNEL`] and counts lookups.
struct Operator {
    lookups: AtomicUsize,
    project: String,
    channel: ChannelConfig,
    pause: Mutex<Option<LookupPause>>,
}

struct LookupPause {
    at: usize,
    started: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

impl Operator {
    fn answer<T: Send + 'static>(&self, value: T) -> DirectoryCall<'_, T> {
        let index = self.lookups.fetch_add(1, Ordering::SeqCst);
        let pause = {
            let mut slot = self.pause.lock().unwrap();
            if slot.as_ref().is_some_and(|pause| pause.at == index) {
                slot.take()
            } else {
                None
            }
        };
        Box::pin(async move {
            if let Some(pause) = pause {
                pause.started.notify_one();
                pause.resume.notified().await;
            }
            Ok(value)
        })
    }
}

impl OperatorDirectory for Operator {
    fn caller_project<'a>(&'a self, _: &'a str) -> DirectoryCall<'a, Option<String>> {
        self.answer(Some(self.project.clone()))
    }
    fn agent_type<'a>(&'a self, _: &'a str) -> DirectoryCall<'a, Option<Value>> {
        self.answer(Some(json!("a4-synthetic-operator")))
    }
    fn installed_agent<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> DirectoryCall<'a, Option<InstalledAgent>> {
        self.answer(Some(InstalledAgent {
            enabled: true,
            operator_messaging: true,
            communications_admin: false,
        }))
    }
    fn channels<'a>(&'a self) -> DirectoryCall<'a, Vec<ChannelConfig>> {
        self.answer(vec![self.channel.clone()])
    }
    fn active_channel<'a>(&'a self, _: &'a str) -> DirectoryCall<'a, Option<ChannelConfig>> {
        self.answer(Some(self.channel.clone()))
    }
    fn identity<'a>(&'a self, _: Uuid, _: &'a str) -> DirectoryCall<'a, Option<OperatorIdentity>> {
        let metadata =
            Map::from_iter([("telegram_dm_conversation_id".into(), json!(OPERATOR_CHAT))]);
        self.answer(Some(OperatorIdentity {
            id: Uuid::from_u128(1),
            metadata,
        }))
    }
}

/// Telegram's channel settings store: no attachment call stores any.
struct NoWrites;

impl ChannelConfigWriter for NoWrites {
    fn update<'a>(
        &'a self,
        _: Uuid,
        _: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async { Err(AdapterError::Platform("unexpected store".into())) })
    }
}

struct FixtureSecrets;

impl SecretLookup for FixtureSecrets {
    fn resolve(&self, name: &str) -> Option<String> {
        match name {
            "fixture-ref" => Some("a4-fixture-slack-bearer".into()),
            "DISCORD_BOT_TOKEN" => Some("a4-fixture-discord-bot".into()),
            _ => None,
        }
    }
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A stored inbound attachment: its row, its parent's row and the parent's digest record.
struct Stored {
    attachment: Uuid,
    message: Uuid,
    digest: String,
}

/// What the adapter had received and how many rows existed at a point.
struct Mark {
    sent: Vec<(String, Vec<u8>)>,
    rows: (i64, i64),
}

struct Rig {
    activation: CommsActivation,
    adapter: Arc<TestAdapter>,
    channels: Arc<Channels>,
    delivery: Arc<AttachmentDelivery>,
    tools: ToolRegistry,
    directory: Arc<Operator>,
    pool: Arc<Pool>,
    a: ChannelConfig,
    b: ChannelConfig,
    c: ChannelConfig,
    machine: String,
    project: String,
    owner: String,
    seat: String,
    checkout: PathBuf,
    outside: PathBuf,
    _dir: TempDir,
    _database: RunDatabase,
}

impl Rig {
    /// The isolated hub, a composed owner whose channel `a` is active on the fixture adapter,
    /// and delivery over channels `a`, `b` and `c` (no `default_destination` anywhere).
    async fn open() -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated A4 hub")?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-comms-attachments-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let home = base.join("home");
        let mut private = std::fs::DirBuilder::new();
        private.mode(0o700).recursive(true);
        private.create(home.join("comms_attachments"))?;
        let (checkout, outside) = (base.join("checkout"), base.join("outside"));
        std::fs::create_dir_all(&checkout)?;
        std::fs::create_dir_all(&outside)?;

        let (owner, machine, project) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let root = text(&checkout).replace('\'', "''");
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{owner}', '{owner}@fixture.test', 'Fixture', 'x'); \
                 INSERT INTO machines (id, hostname, owner_user_id) \
                 VALUES ('{machine}', '{machine}', '{owner}'); \
                 INSERT INTO projects (id, name) VALUES ('{project}', 'a4-{project}'); \
                 INSERT INTO project_checkouts (machine_id, project_id, root_path) \
                 VALUES ('{machine}', '{project}', '{root}');"
            ))
            .await?;

        let adapter = Arc::new(TestAdapter::default());
        let (_, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([
                ("communications.auto_create_sessions".into(), json!(false)),
                (BASE_URL_KEY.into(), json!("http://127.0.0.1:1")),
                (ATTACHMENT_CAP_KEY.into(), json!(CAP)),
            ])),
        });
        let inputs = NativeCommsInputs {
            pool: pool.clone(),
            machine_id: machine,
            actions: CommsActions::Supplied(Arc::new(Actions)),
            adapters: Arc::new(OneAdapter(adapter.clone())),
            secrets: Arc::new(SecretStore::new(pool.clone(), home.clone())),
        };
        let activation = CommsActivation::compose(true, &home, config.clone(), inputs)
            .map_err(|error| anyhow::anyhow!("native composition failed: {error}"))?
            .context("native owner enabled for the isolated fixture")?;
        let channels = Arc::new(Channels::default());
        let delivery = Arc::new(AttachmentDelivery::new(DeliveryParts {
            pool: pool.clone(),
            channels: channels.clone(),
            files: Arc::new(AttachmentRoot::open(&home).context("open the attachment root")?),
            config,
            machine_id: machine.to_string(),
        }));
        let operator_config = Map::from_iter([
            ("operator_project_id".into(), json!(project.to_string())),
            ("allow_from".into(), json!([OPERATOR_CHAT])),
        ]);
        let directory = Arc::new(Operator {
            lookups: AtomicUsize::new(0),
            project: project.to_string(),
            channel: channel(OPERATOR_CHANNEL, "telegram", operator_config),
            pause: Mutex::default(),
        });
        let sender = Arc::new(DeliverySend::new(delivery.clone()));
        let reports = Arc::new(
            gobby_daemon::comms_activation::operator_reports::OperatorReports::new(
                pool.clone(),
                directory.clone(),
                sender.clone(),
                machine,
            ),
        );
        let tools = ToolRegistry::new(vec![
            Box::new(
                SendAttachmentTools::new(
                    pool.clone(),
                    sender,
                    directory.clone(),
                    machine.to_string(),
                )
                .with_reports(reports.clone()),
            ),
            Box::new(reports.as_ref().clone()),
        ])?;
        let rig = Self {
            activation,
            adapter: adapter.clone(),
            channels,
            delivery,
            tools,
            directory,
            pool,
            a: channel("a4-source", "slack", Map::new()),
            b: channel("a4-destination", "slack", Map::new()),
            c: channel("a4-bare", "slack", Map::new()),
            machine: machine.to_string(),
            project: project.to_string(),
            owner: owner.to_string(),
            seat: Uuid::new_v4().to_string(),
            checkout,
            outside,
            _dir: dir,
            _database: database,
        };
        for channel in [&rig.a, &rig.b, &rig.c, &rig.directory.channel] {
            rig.connect(channel, adapter.on(&channel.name)).await?;
        }
        rig.activation.runtime().activate(&rig.a).await?;
        Ok(rig)
    }

    /// Seeds `config` on the hub and connects it to delivery over `adapter`.
    async fn connect(
        &self,
        config: &ChannelConfig,
        adapter: Arc<dyn ChannelAdapter>,
    ) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &config.id,
                    &config.channel_type,
                    &config.name,
                    &config.enabled,
                    &Value::Object(config.config_json.clone()),
                ],
            )
            .await?;
        let active = ActiveChannel {
            config: config.clone(),
            adapter,
        };
        self.channels
            .0
            .lock()
            .unwrap()
            .insert(config.name.clone(), active);
        Ok(())
    }

    /// Stores `bytes` as an inbound attachment on channel `a` through the real sink.
    async fn store(&self, key: &str, bytes: &[u8]) -> Result<Stored> {
        self.adapter.serve(bytes);
        let message = InboundMessage {
            content: "fixture inbound".into(),
            content_type: "text".into(),
            platform_message_id: Some(key.into()),
            platform_thread_id: None,
            platform_destination: DEST_A.into(),
            sender: None,
            attachments: vec![InboundAttachment {
                platform_file_id: key.into(),
                filename: Some("inbound.bin".into()),
                content_type: None,
                media_type: None,
            }],
            metadata: Map::new(),
        };
        self.activation
            .inbound()
            .handle_inbound(&self.a.name, vec![message])
            .await
            .map_err(|error| anyhow::anyhow!("store the inbound fixture: {error}"))?;
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT a.id, m.id, m.metadata_json FROM comms_attachments a \
                 JOIN comms_messages m ON m.id = a.message_id \
                 WHERE m.channel_id = $1 AND m.platform_message_id = $2",
                &[&self.a.id, &key],
            )
            .await?;
        let (attachment, message, metadata): (Uuid, Uuid, Value) =
            (row.get(0), row.get(1), row.get(2));
        let digest = metadata["attachment_sha256"][attachment.to_string()]
            .as_str()
            .context("the sink wrote the digest record")?
            .to_owned();
        assert_eq!(
            digest,
            sha_hex(bytes),
            "the sink records the stored bytes' digest"
        );
        Ok(Stored {
            attachment,
            message,
            digest,
        })
    }

    /// The digest-record variants of A4.1 and A4.2, each a whole record or none.
    fn digest_variants(stored: &Stored) -> Vec<(&'static str, Option<Value>)> {
        let upper = stored.digest.to_uppercase();
        assert_ne!(upper, stored.digest, "the fixture digest has a hex letter");
        let record = |digest: String| {
            let record = Map::from_iter([(stored.attachment.to_string(), json!(digest))]);
            Some(Value::Object(record))
        };
        vec![
            ("no record", None),
            ("uppercase", record(upper)),
            ("63 characters", record(stored.digest[..63].to_owned())),
            ("non-hex", record(format!("g{}", &stored.digest[1..]))),
            ("other bytes", record(sha_hex(b"other bytes"))),
        ]
    }

    /// One `jsonb` update of the parent's `attachment_sha256` record.
    async fn set_record(&self, message: Uuid, record: Option<Value>) -> Result<()> {
        let client = self.pool.get().await?;
        match record {
            None => {
                client
                    .execute(
                        "UPDATE comms_messages SET metadata_json = \
                         metadata_json - 'attachment_sha256' WHERE id = $1",
                        &[&message],
                    )
                    .await?
            }
            Some(record) => {
                client
                    .execute(
                        "UPDATE comms_messages SET metadata_json = \
                         jsonb_set(metadata_json, '{attachment_sha256}', $2) WHERE id = $1",
                        &[&message, &record],
                    )
                    .await?
            }
        };
        Ok(())
    }

    async fn restore(&self, stored: &Stored) -> Result<()> {
        let record = Map::from_iter([(stored.attachment.to_string(), json!(stored.digest))]);
        self.set_record(stored.message, Some(Value::Object(record)))
            .await
    }

    async fn rows(&self) -> Result<(i64, i64)> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT (SELECT count(*) FROM comms_messages), \
                        (SELECT count(*) FROM comms_attachments)",
                &[],
            )
            .await?;
        Ok((row.get(0), row.get(1)))
    }

    /// Every `comms_*` row, as text.
    async fn comms_rows(&self) -> Result<String> {
        let client = self.pool.get().await?;
        let tables = client
            .query(
                "SELECT table_name::text FROM information_schema.tables \
                 WHERE table_schema = 'public' AND table_name LIKE 'comms\\_%'",
                &[],
            )
            .await?;
        let mut rows = String::new();
        for table in tables {
            let table: String = table.get(0);
            let sql = format!("SELECT to_jsonb(t)::text FROM \"{table}\" t");
            for row in client.query(&sql, &[]).await? {
                rows.push_str(&row.get::<_, String>(0));
            }
        }
        Ok(rows)
    }

    async fn mark(&self) -> Result<Mark> {
        Ok(Mark {
            sent: self.adapter.sent(),
            rows: self.rows().await?,
        })
    }

    /// An admission refusal: no adapter call, the byte log unchanged and no row written.
    async fn unchanged(&self, mark: &Mark, what: &str) -> Result<()> {
        assert_eq!(
            self.adapter.sent(),
            mark.sent,
            "{what}: adapter call delta 0"
        );
        assert_eq!(
            self.rows().await?,
            mark.rows,
            "{what}: row counts unchanged"
        );
        Ok(())
    }

    /// The newest outbound message row and its attachment row.
    async fn last_send(&self) -> Result<(Value, Value)> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT to_jsonb(m), to_jsonb(a) FROM comms_messages m \
                 JOIN comms_attachments a ON a.message_id = m.id \
                 WHERE m.direction = 'outbound' ORDER BY m.created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .context("no recorded attachment send")?;
        Ok((row.get(0), row.get(1)))
    }

    /// A provider refusal: exactly one more call, carrying `bytes`, and one more message and
    /// attachment row, both for a failed send.
    async fn one_call(&self, mark: &Mark, bytes: &[u8], what: &str) -> Result<Mark> {
        let sent = self.adapter.sent();
        assert_eq!(
            sent.len(),
            mark.sent.len() + 1,
            "{what}: adapter call delta 1"
        );
        assert_eq!(
            sent.last().map(|(_, sent)| sent.as_slice()),
            Some(bytes),
            "{what}"
        );
        assert_eq!(
            self.rows().await?,
            (mark.rows.0 + 1, mark.rows.1 + 1),
            "{what}: one more message row and attachment row"
        );
        let (message, _) = self.last_send().await?;
        assert_eq!(message["status"], "failed", "{what}");
        self.mark().await
    }

    fn scope(&self) -> AttachmentScope<'_> {
        AttachmentScope {
            machine_id: &self.machine,
            project_id: Some(self.project.as_str()),
            caller: None,
        }
    }

    /// An operator credential's call in the project: no calling session.
    fn credential(&self) -> ToolContext {
        ToolContext {
            project_id: Some(self.project.clone()),
            machine_id: Some(self.machine.clone()),
            caller: Some(ToolCaller::ApiKey {
                user_id: self.owner.clone(),
            }),
            ..ToolContext::default()
        }
    }

    /// A session's own call in the project.
    fn seat(&self) -> ToolContext {
        ToolContext {
            session_id: Some(self.seat.clone()),
            caller: Some(ToolCaller::Session {
                session_id: self.seat.clone(),
                user_id: None,
                project_id: self.project.clone(),
            }),
            ..self.credential()
        }
    }

    async fn tool(&self, tool: &str, context: ToolContext, arguments: Value) -> Result<Value> {
        self.tools
            .call(SERVER, tool, context, arguments)
            .await
            .map_err(|error| anyhow::anyhow!("{tool} failed: {error:?}"))
    }

    /// `send_attachment` of `path` to channel `b`.
    async fn send_tool(&self, path: &Path) -> Result<Value> {
        let arguments = json!({
            "channel": self.b.name,
            "file_path": text(path),
            "metadata": {"platform_destination": DEST_B},
        });
        self.tool(SEND, self.credential(), arguments).await
    }

    async fn send(
        &self,
        path: &Path,
        destination: &Destination,
    ) -> Result<Option<String>, DeliveryError> {
        self.delivery
            .send(&self.scope(), &text(path), destination)
            .await
    }

    fn file(&self, relative: &str, bytes: &[u8]) -> Result<PathBuf> {
        write(&self.checkout.join(relative), bytes)
    }

    fn fifo(&self, relative: &str) -> Result<PathBuf> {
        let path = self.checkout.join(relative);
        std::fs::create_dir_all(path.parent().context("a parent")?)?;
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `name` is a valid NUL-terminated string that outlives the call.
        let status = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(status, 0, "create the fifo");
        Ok(path)
    }

    /// The five S1 requests inside the checkout that no admission may send.
    fn unadmitted(&self) -> Result<Vec<(&'static str, PathBuf)>> {
        use std::os::unix::fs::symlink;
        let root = &self.checkout;
        self.file("s1/real/f.bin", b"s1 regular")?;
        self.file("s1/a/file", b"s1 traversal target")?;
        std::fs::create_dir_all(root.join("s1/a/sibling"))?;
        symlink(root.join("s1/real/f.bin"), root.join("s1/leaf.bin"))?;
        symlink(root.join("s1/real"), root.join("s1/linked"))?;
        symlink(root.join("s1/a/sibling"), root.join("s1/a/link"))?;
        Ok(vec![
            ("leaf symlink", root.join("s1/leaf.bin")),
            ("directory symlink", root.join("s1/linked/f.bin")),
            ("fifo", self.fifo("s1/pipe.fifo")?),
            ("directory", root.join("s1/real")),
            ("parent traversal", root.join("s1/a/link/../file")),
        ])
    }
}

fn channel(name: &str, channel_type: &str, config_json: Map<String, Value>) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::new_v4(),
        name: name.into(),
        channel_type: channel_type.into(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

fn to(channel: &str, destination: Option<&str>) -> Destination {
    let metadata = destination
        .map(|destination| Map::from_iter([("platform_destination".into(), json!(destination))]))
        .unwrap_or_default();
    Destination {
        channel: channel.into(),
        metadata,
        caption: "fixture caption".into(),
    }
}

fn write(path: &Path, bytes: &[u8]) -> Result<PathBuf> {
    std::fs::create_dir_all(path.parent().context("a parent")?)?;
    std::fs::write(path, bytes)?;
    Ok(path.to_owned())
}

fn text(path: &Path) -> String {
    path.to_str().expect("a UTF-8 fixture path").to_owned()
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn position(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The bytes of the one file part of a multipart request. A body with no file part, or with
/// more than one, fails the row, so a wrong part or extra file bytes cannot pass.
fn file_part(request: &fake_http::Request) -> Vec<u8> {
    let content_type = request
        .header("content-type")
        .expect("a multipart content type");
    let boundary = content_type
        .split(';')
        .find_map(|param| param.trim().strip_prefix("boundary="))
        .expect("a multipart boundary")
        .trim_matches('"');
    // Each delimiter is CRLF, `--` and the boundary; the leading CRLF gives the first one
    // the same form, and the CRLF before a delimiter is never part of the content.
    let delimiter = format!("\r\n--{boundary}").into_bytes();
    let mut body = b"\r\n".to_vec();
    body.extend_from_slice(&request.body);
    let mut files = Vec::new();
    let mut rest = body.as_slice();
    while let Some(at) = position(rest, &delimiter) {
        let part = &rest[..at];
        rest = &rest[at + delimiter.len()..];
        if let Some(blank) = position(part, b"\r\n\r\n")
            && String::from_utf8_lossy(&part[..blank]).contains("filename=")
        {
            files.push(part[blank + 4..].to_vec());
        }
    }
    assert_eq!(files.len(), 1, "exactly one file part");
    files.remove(0)
}

fn socket(fake: &FakeHttp) -> Result<SocketAddr> {
    Ok(fake.root().trim_start_matches("http://").parse()?)
}

fn shown<T: std::fmt::Debug>(result: &Result<T, DeliveryError>) -> String {
    match result {
        Ok(value) => format!("{value:?}"),
        Err(error) => format!("{error} {error:?}"),
    }
}

fn telegram_ok(result: Value) -> Reply {
    Reply::json(&json!({"ok": true, "result": result}))
}

#[tokio::test(flavor = "current_thread")]
async fn download_rejects_missing_malformed_or_mismatched_digest() -> Result<()> {
    let rig = Rig::open().await?;
    let stored = rig.store("a4-1", b"a4.1 stored bytes").await?;
    let bytes = rig
        .delivery
        .download(rig.a.id, stored.attachment)
        .await
        .expect(COMPOSED);
    assert_eq!(bytes, b"a4.1 stored bytes");

    let mark = rig.mark().await?;
    for (label, record) in Rig::digest_variants(&stored) {
        rig.set_record(stored.message, record).await?;
        let refused = rig.delivery.download(rig.a.id, stored.attachment).await;
        assert_eq!(refused, Err(DeliveryError::Refused), "{label}");
        rig.unchanged(&mark, label).await?;
    }
    rig.restore(&stored).await?;
    // S3: the parent's own channel is compared, never taken as authority.
    let refused = rig.delivery.download(rig.b.id, stored.attachment).await;
    assert_eq!(refused, Err(DeliveryError::Refused), "consumer mismatch");
    rig.unchanged(&mark, "consumer mismatch").await?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn resend_rejects_missing_malformed_or_mismatched_digest() -> Result<()> {
    let rig = Rig::open().await?;
    let stored = rig.store("a4-2", b"a4.2 stored bytes").await?;
    let to_b = to(&rig.b.name, Some(DEST_B));
    let sent = rig
        .delivery
        .resend(rig.a.id, stored.attachment, &to_b)
        .await
        .expect(COMPOSED);
    assert_eq!(sent.as_deref(), Some("a4-sent"));
    assert_eq!(
        rig.adapter.sent(),
        vec![(DEST_B.to_owned(), b"a4.2 stored bytes".to_vec())]
    );
    assert_eq!(
        rig.adapter.sent_on(),
        vec![rig.b.name.clone()],
        "delivered on B"
    );

    let mark = rig.mark().await?;
    for (label, record) in Rig::digest_variants(&stored) {
        rig.set_record(stored.message, record).await?;
        let refused = rig
            .delivery
            .resend(rig.a.id, stored.attachment, &to_b)
            .await;
        assert_eq!(refused, Err(DeliveryError::Refused), "{label}");
        rig.unchanged(&mark, label).await?;
    }
    rig.restore(&stored).await?;
    // S3: naming the parent's channel as the destination supplies no consumer authority.
    let to_a = to(&rig.a.name, Some(DEST_A));
    let refused = rig
        .delivery
        .resend(rig.b.id, stored.attachment, &to_a)
        .await;
    assert_eq!(refused, Err(DeliveryError::Refused), "consumer mismatch");
    rig.unchanged(&mark, "consumer mismatch").await?;
    // F2: no explicit destination and no `default_destination` on channel `c`.
    let refused = rig
        .delivery
        .resend(rig.a.id, stored.attachment, &to(&rig.c.name, None))
        .await;
    assert_eq!(refused, Err(DeliveryError::Refused), "no destination");
    rig.unchanged(&mark, "no destination").await?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn source_replacement_never_sends_or_persists() -> Result<()> {
    let rig = Rig::open().await?;
    let source = rig.file("swap/source.bin", b"a4.3 original")?;
    let replacement = rig.file("swap/replacement.bin", b"a4.3 replacement")?;
    let before = rig.mark().await?;
    let (from, onto) = (replacement.clone(), source.clone());
    rig.adapter.during_next(move || {
        std::fs::rename(&from, &onto).expect("replace the source name during the send");
    });
    rig.send(&source, &to(&rig.b.name, Some(DEST_B)))
        .await
        .expect(COMPOSED);
    assert_eq!(
        rig.adapter.sent(),
        vec![(DEST_B.to_owned(), b"a4.3 original".to_vec())]
    );
    assert_eq!(
        std::fs::read(&source)?,
        b"a4.3 replacement",
        "the name now reads other bytes"
    );
    assert_eq!(
        rig.rows().await?,
        (before.rows.0 + 1, before.rows.1 + 1),
        "a send persists one message row and one attachment row"
    );
    let (message, attachment) = rig.last_send().await?;
    assert_eq!(message["status"], "sent");
    assert_eq!(attachment["filename"], "source.bin");

    let mark = rig.mark().await?;
    for (label, path) in rig.unadmitted()? {
        let refused = rig.send(&path, &to(&rig.b.name, Some(DEST_B))).await;
        assert_eq!(refused, Err(DeliveryError::Refused), "{label}: seam");
        rig.unchanged(&mark, label).await?;
        assert_eq!(
            rig.send_tool(&path).await?,
            refusal(NOT_A_FILE),
            "{label}: tool"
        );
        rig.unchanged(&mark, label).await?;
    }
    let oversize = rig.file("swap/oversize.bin", &[b'x'; CAP as usize + 1])?;
    let refused = rig.send(&oversize, &to(&rig.b.name, Some(DEST_B))).await;
    assert_eq!(refused, Err(DeliveryError::Refused), "cap + 1");
    rig.unchanged(&mark, "cap + 1").await?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn attachment_errors_and_records_are_public_safe() -> Result<()> {
    let rig = Rig::open().await?;
    let bytes = b"a4.4 public bytes";
    let good = rig.file(&format!("{FOLDER_MARKER}-dir/{NAME_MARKER}.bin"), bytes)?;
    rig.send(&good, &to(&rig.b.name, Some(DEST_B)))
        .await
        .expect(COMPOSED);

    let mark = rig.mark().await?;
    let log = LogBuffer::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let capture = tracing::subscriber::set_default(subscriber);
    tracing::trace!("a4 capture armed");
    let mut answers = Vec::new();

    // S2: a path outside every root, at both tool origins.
    let outside = write(
        &rig.outside
            .join(format!("{FOLDER_MARKER}-out/{NAME_MARKER}.txt")),
        b"outside",
    )?;
    let answer = rig.send_tool(&outside).await?;
    assert_eq!(answer, refusal(OUTSIDE), "send_attachment");
    answers.push(answer.to_string());
    let arguments = json!({"channel": OPERATOR_CHANNEL, "file_path": text(&outside)});
    let answer = rig.tool(OPERATOR, rig.seat(), arguments).await?;
    assert_eq!(answer, refusal(OUTSIDE), "send_operator_attachment");
    answers.push(answer.to_string());
    rig.unchanged(&mark, "outside every root").await?;

    // T1: an admission refusal inside a root.
    let fifo = rig.fifo(&format!("{FOLDER_MARKER}-dir/{NAME_MARKER}.fifo"))?;
    let refused = rig.send(&fifo, &to(&rig.b.name, Some(DEST_B))).await;
    assert_eq!(refused, Err(DeliveryError::Refused), "marker fifo: seam");
    answers.push(shown(&refused));
    let answer = rig.send_tool(&fifo).await?;
    assert_eq!(answer, refusal(NOT_A_FILE), "marker fifo: tool");
    answers.push(answer.to_string());
    rig.unchanged(&mark, "marker fifo").await?;

    // T1: a provider refusal whose text carries the marker.
    rig.adapter
        .refuse_next(&format!("{PROVIDER_MARKER} provider detail"));
    let refused = rig.send(&good, &to(&rig.b.name, Some(DEST_B))).await;
    assert_eq!(
        refused,
        Err(DeliveryError::ProviderRefused),
        "provider: seam"
    );
    answers.push(shown(&refused));
    let mark = rig.one_call(&mark, bytes, "provider: seam").await?;
    rig.adapter
        .refuse_next(&format!("{PROVIDER_MARKER} provider detail"));
    let mut answer = rig.send_tool(&good).await?;
    rig.one_call(&mark, bytes, "provider: tool").await?;
    let (message, attachment) = rig.last_send().await?;
    assert_eq!(answer["success"], false, "provider: tool");
    assert_eq!(answer["message"]["id"], message["id"]);
    assert_eq!(answer["message"]["status"], "failed");
    assert_eq!(answer["message"]["error"], "platform call failed");
    assert_eq!(answer["attachment"]["id"], attachment["id"]);
    assert_eq!(answer["attachment"]["message_id"], message["id"]);
    // The caller named the file, so the answer may repeat its name, in this field only.
    let name = answer["attachment"]["filename"].take();
    assert_eq!(name, format!("{NAME_MARKER}.bin"));
    answers.push(answer.to_string());
    drop(capture);

    let log = String::from_utf8(log.0.lock().unwrap().clone())?;
    assert!(
        log.contains("a4 capture armed"),
        "the capture saw the test thread"
    );
    let rows = rig.comms_rows().await?;
    for marker in [FOLDER_MARKER, NAME_MARKER, PROVIDER_MARKER] {
        for answer in &answers {
            assert!(!answer.contains(marker), "returned value: {answer}");
        }
        assert!(!log.contains(marker), "the log carries {marker}");
    }
    for marker in [FOLDER_MARKER, PROVIDER_MARKER] {
        assert!(!rows.contains(marker), "a comms_* row carries {marker}");
    }
    let named: i64 = rig
        .pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM comms_attachments WHERE filename = $1",
            &[&format!("{NAME_MARKER}.bin")],
        )
        .await?
        .get(0);
    assert_eq!(named, 3, "the sent file and the two refused ones");
    assert_eq!(
        rows.matches(NAME_MARKER).count(),
        3,
        "the file name is stored in comms_attachments.filename only"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn attachment_sender_preserves_origin_policy() -> Result<()> {
    let rig = Rig::open().await?;
    let bytes = b"a4.5 origin bytes";
    let good = rig.file("origin/report.bin", bytes)?;
    // R2 control: refused before the operator lookups and before the send seam.
    let daemon = ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
        ..rig.seat()
    };
    let arguments = json!({"channel": OPERATOR_CHANNEL, "file_path": text(&good)});
    let answer = rig.tool(OPERATOR, daemon, arguments).await?;
    assert_eq!(answer, refusal(DAEMON_RUN_REFUSED));
    assert_eq!(rig.directory.lookups.load(Ordering::SeqCst), 0);
    assert!(
        rig.adapter.sent().is_empty(),
        "the control never reaches the adapter"
    );

    let answer = rig.send_tool(&good).await?;
    assert!(answer.get("success").is_none(), "{COMPOSED}: {answer}");
    assert_eq!(
        rig.adapter.sent(),
        vec![(DEST_B.to_owned(), bytes.to_vec())]
    );

    let mark = rig.mark().await?;
    let oversize = rig.file("origin/oversize.bin", &[b'x'; CAP as usize + 1])?;
    assert_eq!(
        rig.send_tool(&oversize).await?,
        refusal(&format!("content exceeds {CAP} bytes")),
        "cap + 1"
    );
    rig.unchanged(&mark, "cap + 1").await?;
    let foreign = write(&rig.outside.join("origin/foreign.bin"), bytes)?;
    assert_eq!(
        rig.send_tool(&foreign).await?,
        refusal(OUTSIDE),
        "outside the roots"
    );
    rig.unchanged(&mark, "outside the roots").await?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn live_transports_send_only_admitted_attachment_bytes() -> Result<()> {
    let rig = Rig::open().await?;

    // Telegram: three connect calls, then a 429 and the retried multipart.
    let telegram_http = FakeHttp::serve(vec![
        telegram_ok(json!({"id": 99, "username": "gobbybot"})),
        telegram_ok(json!(true)),
        telegram_ok(json!(true)),
        Reply::Answer(
            429,
            vec![("content-type", "application/json".to_owned())],
            json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 0}}).to_string(),
        ),
        telegram_ok(json!({"message_id": 1})),
    ]);
    let telegram = TelegramAdapter::with_api_root(&telegram_http.root(), Arc::new(NoWrites));
    let telegram_config = Map::from_iter([("bot_token".into(), json!(TELEGRAM_TOKEN))]);
    let telegram_channel = channel("a4-telegram", "telegram", telegram_config);
    telegram.connect(&telegram_channel, &FixtureSecrets).await?;
    let telegram_bytes = b"a4.6 telegram bytes";
    let telegram_source = rig.file("live/telegram.bin", telegram_bytes)?;
    let telegram = TestAdapter::wrapping(Arc::new(telegram), telegram_source.clone());
    rig.connect(&telegram_channel, telegram.clone()).await?;
    rig.send(&telegram_source, &to("a4-telegram", Some("4242")))
        .await
        .expect(COMPOSED);

    // Slack: allocation and upload.
    let media = FakeHttp::serve(vec![Reply::Answer(200, Vec::new(), String::new())]);
    let api = FakeHttp::serve(vec![
        Reply::json(&json!({"ok": true, "user_id": "U12345"})),
        Reply::json(&json!({
            "ok": true,
            "upload_url": format!("{}/upload/v1/a4", media.root()),
            "file_id": "F123456",
        })),
        Reply::Answer(
            200,
            vec![("content-type", "application/json".to_owned())],
            SLACK_COMPLETION.to_owned(),
        ),
    ]);
    let slack = SlackAdapter::for_loopback(&format!("{}/api/", api.root()), Some(&media.root()))?;
    let slack_config = Map::from_iter([("bot_token".into(), json!("fixture-ref"))]);
    let slack_channel = channel("a4-slack", "slack", slack_config);
    slack.connect(&slack_channel, &FixtureSecrets).await?;
    let slack_bytes = b"a4.6 slack bytes";
    let slack_source = rig.file("live/slack.bin", slack_bytes)?;
    let slack = TestAdapter::wrapping(Arc::new(slack), slack_source.clone());
    rig.connect(&slack_channel, slack.clone()).await?;
    rig.send(&slack_source, &to("a4-slack", Some("C12345")))
        .await?;

    // Discord: one multipart.
    let discord_http = FakeHttp::serve(vec![Reply::json(&json!({"id": "900"}))]);
    let discord = DiscordAdapter::with_loopback(socket(&discord_http)?)?;
    let discord_channel = channel("a4-discord", "discord", Map::new());
    discord.connect(&discord_channel, &FixtureSecrets).await?;
    let discord_bytes = b"a4.6 discord bytes";
    let discord_source = rig.file("live/discord.bin", discord_bytes)?;
    let discord = TestAdapter::wrapping(Arc::new(discord), discord_source.clone());
    rig.connect(&discord_channel, discord.clone()).await?;
    rig.send(&discord_source, &to("a4-discord", Some("channel_123")))
        .await?;

    // T2: each shim removed its source before the first request, so every byte below was
    // built from the admitted bytes.
    for (shim, source) in [
        (&telegram, &telegram_source),
        (&slack, &slack_source),
        (&discord, &discord_source),
    ] {
        assert_eq!(shim.sent().len(), 1, "{}", source.display());
        assert!(!source.exists(), "{}", source.display());
    }
    let heard = telegram_http.finish();
    assert_eq!(heard.len(), 5, "connect, the 429 attempt and its retry");
    assert_eq!(heard[3].path, heard[4].path, "the retry repeats the call");
    for attempt in &heard[3..] {
        assert_eq!(
            file_part(attempt),
            telegram_bytes,
            "each attempt's file part"
        );
    }
    let api = api.finish();
    assert_eq!(api.len(), 3, "auth, allocation and completion");
    let length = form_urlencoded::parse(&api[1].body)
        .find(|(key, _)| key == "length")
        .map(|(_, value)| value.into_owned());
    assert_eq!(
        length,
        Some(slack_bytes.len().to_string()),
        "allocation length"
    );
    let media = media.finish();
    assert_eq!(media.len(), 1);
    assert_eq!(media[0].body, slack_bytes, "upload body");
    let heard = discord_http.finish();
    assert_eq!(heard.len(), 1);
    assert_eq!(file_part(&heard[0]), discord_bytes, "Discord file part");

    // Cap and digest refusals reach no transport.
    let refuse_http = FakeHttp::serve(vec![Reply::json(&json!({"id": "unexpected"}))]);
    let refusing = DiscordAdapter::with_loopback(socket(&refuse_http)?)?;
    let refuse_channel = channel("a4-discord-refused", "discord", Map::new());
    refusing.connect(&refuse_channel, &FixtureSecrets).await?;
    let kept = rig.file("live/kept.bin", b"kept")?;
    let refusing = TestAdapter::wrapping(Arc::new(refusing), kept.clone());
    rig.connect(&refuse_channel, refusing.clone()).await?;
    let to_refused = to("a4-discord-refused", Some("channel_123"));
    let oversize = rig.file("live/oversize.bin", &[b'x'; CAP as usize + 1])?;
    assert_eq!(
        rig.send(&oversize, &to_refused).await,
        Err(DeliveryError::Refused),
        "cap + 1"
    );
    let stored = rig.store("a4-6", b"a4.6 stored bytes").await?;
    rig.set_record(stored.message, None).await?;
    let refused = rig
        .delivery
        .resend(rig.a.id, stored.attachment, &to_refused)
        .await;
    assert_eq!(refused, Err(DeliveryError::Refused), "no digest record");

    // L5: Teams and SMS take no local bytes.
    // A recording reply: any request that reaches the listener is kept and fails the row,
    // whatever the adapter counter says.
    let idle = FakeHttp::serve(vec![Reply::json(&json!({}))]);
    let address = socket(&idle)?;
    let mut local = Vec::new();
    for (name, kind, adapter) in [
        (
            "a4-teams",
            "teams",
            Arc::new(TeamsAdapter::for_loopback(address, address, TEAMS_SERVICE)?)
                as Arc<dyn ChannelAdapter>,
        ),
        (
            "a4-sms",
            "sms",
            Arc::new(SmsAdapter::with_loopback(address)?) as Arc<dyn ChannelAdapter>,
        ),
    ] {
        let source = rig.file(&format!("live/{kind}.bin"), b"local bytes")?;
        let shim = TestAdapter::wrapping(adapter, source.clone());
        rig.connect(&channel(name, kind, Map::new()), shim.clone())
            .await?;
        let refused = rig.send(&source, &to(name, Some("+15550100"))).await;
        assert_eq!(refused, Err(DeliveryError::Refused), "{kind}");
        local.push((shim, source));
    }
    for (shim, source) in local.iter().chain([(refusing, kept)].iter()) {
        assert!(
            shim.sent().is_empty(),
            "{}: adapter call delta 0",
            source.display()
        );
        assert!(
            source.exists(),
            "{}: the source was never removed",
            source.display()
        );
    }
    assert!(
        refuse_http.finish().is_empty(),
        "the refusals sent no request"
    );
    assert!(idle.finish().is_empty(), "Teams and SMS sent no request");
    Ok(())
}
