#![cfg(unix)]

mod agent_menu;
mod answer_mailbox;
mod approvals;
mod browser_events;
mod chat_replies;
mod chat_turn;
mod native_actions;
mod questions;
mod recorded_sends;

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gobby_agents::messaging::WakeDispatcher;
use gobby_comms::adapter::{
    AdapterCall, ChannelAdapter, FetchedAttachment, InboundAttachment, InboundDelivery,
    InboundMessage, OutboundAttachment, OutboundMessage, PlatformIdentity, SecretLookup,
};
use gobby_comms::inbound::files::StoredInboundAttachment;
use gobby_comms::inbound::{
    AppliedQuestion, InboundCall, InboundComms, InboundIdentity, OperatorQuestionClaim,
    OperatorQuestionFeedback, OperatorTarget, QuestionRoute,
};
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::{ActiveChannels, AdapterFactory};
use gobby_comms::store::{self, StoreError};
use gobby_comms::telegram_actions::{ActionSession, OperatorConversation};
use gobby_comms::telegram_adapter::{
    CallbackAdmission, CallbackCandidate, CallbackGrant, ChannelConfigWriter, TelegramAdapter,
};
use gobby_comms::webhook_ingress::BASE_URL_KEY;
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::comms_activation::{
    CommsActions, CommsActivation, NativeCommsInputs, OperatorIo, OperatorIoInputs,
};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::RunDatabase;
use gobby_voice::stt::{SttEngine, SttError, TranscribeRequest, Transcription, TranscriptionTask};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

const CHAT: &str = "4200";
const WAIT: Duration = Duration::from_secs(5);
const TOKEN: &str = "4215:a3-loopback-fixture";
const WEBHOOK_SECRET: &str = "a3-loopback-webhook";
const WEBHOOK_REFERENCE: &str = "$secret:tg_hook";
const FIRST_AUDIO: &[u8] = b"first admitted";

struct Rig {
    activation: Arc<CommsActivation>,
    actions: Arc<Actions>,
    pool: Arc<Pool>,
    machine: Uuid,
    owner: Uuid,
    home: tempfile::TempDir,
    database: RunDatabase,
}

#[path = "comms_activation_operator/transcript_delivery.rs"]
mod transcript_delivery;

impl Rig {
    async fn new(
        adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
        engine: Option<Arc<dyn SttEngine>>,
        config: Map<String, Value>,
    ) -> Result<Self> {
        Self::with_operator_inputs(
            adapters,
            config,
            OperatorIoInputs {
                stt_engine: engine,
                chat_backend: None,
                telegram_reply_speech: None,
                publisher: None,
                transcript_roots: Vec::new(),
                telegram_adapter: None,
            },
        )
        .await
    }

    async fn with_operator_inputs(
        adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
        config: Map<String, Value>,
        operator: OperatorIoInputs,
    ) -> Result<Self> {
        Self::composed(adapters, config, operator, None).await
    }

    /// With `wakes` the owner answers natively and `actions` is never reached.
    async fn composed(
        adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
        config: Map<String, Value>,
        mut operator: OperatorIoInputs,
        wakes: Option<Arc<dyn WakeDispatcher>>,
    ) -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated A3 hub")?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-comms-operator-test".into(),
                acquire_timeout: WAIT,
            },
        )?);
        let home = tempfile::tempdir()?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(home.path().join("comms_attachments"))?;
        let root = home.path().canonicalize()?;
        operator.transcript_roots.push(root.clone());
        let owner = Uuid::new_v4();
        let machine = Uuid::new_v4();
        let connection = pool.get().await?;
        connection
            .execute(
                "INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, 'Fixture', 'x')",
                &[&owner, &format!("{owner}@fixture.test")],
            )
            .await?;
        connection
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, $2, $3)",
                &[&machine, &machine.to_string(), &owner],
            )
            .await?;
        let deployment = "native-comms-operator-fixture";
        connection
            .execute(
                "INSERT INTO deployment_runtime \
                 (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'synthetic')",
                &[&deployment],
            )
            .await?;
        drop(connection);
        pool.rebind_fence(WriteFence::new(deployment, 1));
        let actions = Arc::new(Actions::new(pool.clone()));
        let adapters = Arc::new(Adapters(Mutex::new(adapters.into_iter().collect())));
        let mut active_values =
            Map::from_iter([("communications.auto_create_sessions".into(), json!(false))]);
        active_values.extend(config);
        let (_, receiver) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(active_values),
        });
        let activation = CommsActivation::compose_with_operator_io(
            true,
            &root,
            receiver,
            NativeCommsInputs {
                pool: pool.clone(),
                machine_id: machine,
                actions: match wakes {
                    Some(wakes) => CommsActions::Native(wakes),
                    None => CommsActions::Supplied(actions.clone()),
                },
                adapters,
                secrets: Arc::new(SecretStore::new(pool.clone(), root.clone())),
            },
            operator,
        )
        .map_err(|error| anyhow::anyhow!("compose operator owner: {error}"))?
        .context("native owner enabled")?;
        Ok(Self {
            activation: Arc::new(activation),
            actions,
            pool,
            machine,
            owner,
            home,
            database,
        })
    }

    async fn seed_channel(&self, channel: &ChannelConfig) -> Result<()> {
        if channel.webhook_secret.as_deref() == Some(WEBHOOK_REFERENCE) {
            SecretStore::new(self.pool.clone(), self.home.path().canonicalize()?)
                .set_in("tg_hook", WEBHOOK_SECRET, "integration", None, None)
                .await?;
        }
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json, webhook_secret) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
                &[
                    &channel.id,
                    &channel.channel_type,
                    &channel.name,
                    &channel.enabled,
                    &Value::Object(channel.config_json.clone()),
                    &channel.webhook_secret,
                ],
            )
            .await?;
        Ok(())
    }

    async fn project(&self) -> Result<Uuid> {
        let project = Uuid::new_v4();
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2)",
                &[&project, &project.to_string()],
            )
            .await?;
        Ok(project)
    }

    async fn session(
        &self,
        project: Uuid,
        status: &str,
        source: &str,
        transcript: Option<&Path>,
    ) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.pool.get().await?.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, transcript_path) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &id,
                &id.to_string(),
                &self.machine,
                &source,
                &project,
                &status,
                &transcript.map(|path| path.to_str().expect("fixture path is UTF-8")),
            ],
        ).await?;
        Ok(id)
    }

    async fn message(&self, channel: &ChannelConfig, id: &str) -> Result<Option<CommsMessage>> {
        Ok(store::message_by_platform_id(
            &self.pool,
            &channel.name,
            id,
            Some(CHAT),
            Some(gobby_comms::model::Direction::Inbound),
        )
        .await?)
    }

    async fn set_status(&self, session: Uuid, status: &str) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET status = $2 WHERE id = $1",
                &[&session, &status],
            )
            .await?;
        Ok(())
    }

    async fn set_transcript(&self, session: Uuid, path: &Path) -> Result<()> {
        let path = path.to_str().expect("fixture path is UTF-8");
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET transcript_path = $2 WHERE id = $1",
                &[&session, &path],
            )
            .await?;
        Ok(())
    }

    fn caller(&self, project: Uuid, session: Uuid) -> Caller {
        Caller::BrowserConfined(Confinement {
            user_id: self.owner.to_string(),
            project_id: project.to_string(),
            session_id: Some(session.to_string()),
            run_id: None,
            expires_at: i64::MAX,
        })
    }

    async fn config(&self, channel: &ChannelConfig) -> Result<Value> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT config_json FROM comms_channels WHERE id = $1",
                &[&channel.id],
            )
            .await?
            .get(0))
    }

    async fn queue_reply(
        &self,
        channel: &ChannelConfig,
        session: Uuid,
        name: &str,
        text: &str,
    ) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let metadata = json!({
            "operator_pending": true,
            "session_route": "reply",
            "chat_id": CHAT,
            "platform_destination": CHAT,
        });
        self.pool.get().await?.execute(
            "INSERT INTO comms_messages \
             (id, channel_id, direction, content, content_type, platform_message_id, session_id, status, metadata_json) \
             VALUES ($1, $2, 'inbound', $3, 'text', $4, $5, 'received', $6)",
            &[&id, &channel.id, &text, &name, &session, &metadata],
        ).await?;
        Ok(id)
    }

    async fn pending(&self, channel: &ChannelConfig) -> Result<Vec<Uuid>> {
        Ok(store::recover_operator_messages(&self.pool, channel.id)
            .await?
            .into_iter()
            .map(|row| row.id)
            .collect())
    }
}

struct Adapters(Mutex<VecDeque<Arc<dyn ChannelAdapter>>>);

impl AdapterFactory for Adapters {
    fn adapter(&self, _: &str) -> Option<Arc<dyn ChannelAdapter>> {
        self.0.lock().unwrap().pop_front()
    }

    fn credential_names<'a>(&self, channel: &'a ChannelConfig) -> Vec<&'a str> {
        channel
            .webhook_secret
            .as_deref()
            .and_then(|reference| reference.strip_prefix("$secret:"))
            .into_iter()
            .collect()
    }
}

fn channel(name: &str) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::new_v4(),
        name: name.into(),
        channel_type: "telegram".into(),
        enabled: true,
        config_json: Map::from_iter([("allow_from".into(), json!([CHAT]))]),
        webhook_secret: None,
    }
}

fn operator_channel(name: &str, project: Uuid) -> ChannelConfig {
    let mut channel = channel(name);
    channel.config_json.extend([
        ("operator_project_id".into(), json!(project)),
        ("telegram_agent_targets".into(), json!({})),
        ("fixture_setting".into(), json!("preserve this setting")),
    ]);
    channel
}

fn memory_adapters<const N: usize>() -> [Arc<dyn ChannelAdapter>; N] {
    std::array::from_fn(|_| Arc::new(MemoryAdapter::default()) as Arc<dyn ChannelAdapter>)
}

fn envelope(id: &str, sender: &str) -> InboundMessage {
    InboundMessage {
        content: "fixture caption".into(),
        content_type: "text".into(),
        platform_message_id: Some(id.into()),
        platform_thread_id: None,
        platform_destination: CHAT.into(),
        sender: Some(PlatformIdentity {
            platform_user_id: sender.into(),
            display_name: None,
        }),
        attachments: Vec::new(),
        metadata: Map::from_iter([
            ("chat_id".into(), json!(CHAT)),
            ("conversation_type".into(), json!("private")),
        ]),
    }
}

#[derive(Default)]
struct MemoryAdapter {
    files: Mutex<HashMap<String, (&'static [u8], &'static str)>>,
    masked_snapshot: Arc<Mutex<Option<PathBuf>>>,
}

impl ChannelAdapter for MemoryAdapter {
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
        panic!("this adapter is never polled")
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("the fixture does not send files")
    }

    fn fetch_attachment<'a>(
        &'a self,
        attachment: &'a InboundAttachment,
        into: &'a Path,
        max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async move {
            let (bytes, content_type) = self.files.lock().unwrap()[&attachment.platform_file_id];
            let size_bytes = bytes.len() as u64;
            assert!(size_bytes <= max_bytes);
            if attachment.platform_file_id == "second.ogg" {
                // The first audio has already been admitted. Give a later pathname read
                // different bytes, then restore the fixture before inspecting stored rows.
                let directory = into.parent().expect("fixture staging directory");
                let snapshot = std::fs::read_dir(directory)
                    .expect("read fixture staging")
                    .map(|entry| entry.expect("read snapshot entry").path())
                    .find(|path| std::fs::read(path).is_ok_and(|bytes| bytes == FIRST_AUDIO))
                    .expect("first admitted audio has been published");
                std::fs::write(&snapshot, b"other contents").expect("mask the fixture snapshot");
                *self.masked_snapshot.lock().unwrap() = Some(snapshot);
            }
            std::fs::write(into, bytes).expect("write the fixture transport response");
            Ok(FetchedAttachment {
                filename: attachment.filename.clone().expect("fixture filename"),
                content_type: content_type.into(),
                size_bytes,
                platform_path: attachment.platform_file_id.clone(),
            })
        })
    }
}

struct Actions {
    pool: Arc<Pool>,
    forwards: Mutex<Vec<(Uuid, Uuid)>>,
    feedback: Mutex<Vec<OperatorQuestionFeedback>>,
    events: Mutex<Vec<Uuid>>,
}

impl Actions {
    fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            forwards: Mutex::default(),
            feedback: Mutex::default(),
            events: Mutex::default(),
        }
    }
}

impl InboundComms for Actions {
    fn channel<'a>(&'a self, _: &'a str) -> InboundCall<'a, Option<ChannelConfig>> {
        unreachable!("the composed store owns channel reads")
    }

    fn bind_first_sender<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        unreachable!("the composed store owns enrollment")
    }

    fn message_by_key<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        unreachable!("the composed store owns deduplication")
    }

    fn outbound_reply<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        unreachable!("the composed store owns outbound lookup")
    }

    fn identity<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<InboundIdentity>> {
        unreachable!("the composed store owns identity reads")
    }

    fn upsert_identity(&self, _: InboundIdentity, _: bool) -> InboundCall<'_, Uuid> {
        unreachable!("the composed store owns identity writes")
    }

    fn session(&self, _: Uuid) -> InboundCall<'_, Option<ActionSession>> {
        unreachable!("the composed store owns session reads")
    }

    fn register_session<'a>(&'a self, _: &'a str) -> InboundCall<'a, Uuid> {
        panic!("ordinary fixture input cannot create sessions")
    }

    fn attached_session<'a>(&'a self, _: Uuid, _: &'a str) -> InboundCall<'a, Option<Uuid>> {
        Box::pin(async { Ok(None) })
    }

    fn track_thread<'a>(&'a self, _: Uuid, _: Uuid, _: &'a str) -> InboundCall<'a, ()> {
        unreachable!("the composed store owns thread tracking")
    }

    fn insert<'a>(
        &'a self,
        _: &'a CommsMessage,
        _: &'a [StoredInboundAttachment],
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        unreachable!("the composed store owns message writes")
    }

    fn settle_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    fn accept_callback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        Box::pin(async { Ok(None) })
    }

    fn handle_session_action<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    fn emit_message_received<'a>(&'a self, message: &'a CommsMessage) -> InboundCall<'a, ()> {
        Box::pin(async {
            self.events.lock().unwrap().push(message.id);
            Ok(())
        })
    }

    fn operator_conversation<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        Box::pin(async {
            Ok(Some(OperatorConversation {
                conversation_id: format!("dm:{CHAT}"),
                session_id: None,
                identity_id: None,
            }))
        })
    }

    fn reconcile_operator_target<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
    ) -> InboundCall<'a, OperatorTarget> {
        Box::pin(async { Ok(OperatorTarget::Nobody) })
    }

    fn claim_offline_notice<'a>(&'a self, _: Uuid, _: &'a str, _: Uuid) -> InboundCall<'a, bool> {
        unreachable!("no offline operator target")
    }

    fn recover_operator_messages(&self, _: Uuid) -> InboundCall<'_, Vec<CommsMessage>> {
        unreachable!("the composed store owns queue recovery")
    }

    fn get_message(&self, _: Uuid) -> InboundCall<'_, Option<CommsMessage>> {
        unreachable!("the composed store owns message reads")
    }

    fn handle_operator_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            let session = message.session_id.expect("drain selected a session");
            store::complete_operator_message(&self.pool, message.id, session)
                .await
                .expect("complete the fixture delivery");
            self.forwards.lock().unwrap().push((channel.id, message.id));
            Ok(true)
        })
    }

    fn classify_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, QuestionRoute> {
        Box::pin(async {
            Ok(if message.content == "answered question" {
                QuestionRoute::Terminal(OperatorQuestionFeedback::AlreadyResolved)
            } else {
                QuestionRoute::NoMatch
            })
        })
    }

    fn claim_operator_question<'a>(
        &'a self,
        claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move { Ok(store::claim_operator_question(&self.pool, claim).await?) })
    }

    fn apply_operator_question<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a CommsMessage,
        _: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion> {
        panic!("a terminal answer must not be applied")
    }

    fn complete_operator_message(&self, _: Uuid, _: Uuid) -> InboundCall<'_, ()> {
        unreachable!("the composed store owns queue completion")
    }

    fn operator_question_feedback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
        _: Option<&'a str>,
        feedback: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.feedback.lock().unwrap().push(feedback) })
    }
}

#[derive(Clone, Copy)]
enum EngineResult {
    Text,
    Error,
    Pending,
    Unavailable,
}

struct SpeechRequest {
    audio: Vec<u8>,
    mime: String,
    task: TranscriptionTask,
    language: Option<String>,
    prompt: Option<String>,
    deadline: Instant,
}

struct RecordingStt {
    result: EngineResult,
    requests: Mutex<Vec<SpeechRequest>>,
}

impl SttEngine for RecordingStt {
    fn is_available(&self) -> bool {
        !matches!(self.result, EngineResult::Unavailable)
    }

    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        self.requests.lock().unwrap().push(SpeechRequest {
            audio: request.audio.to_vec(),
            mime: request.mime_type.into(),
            task: request.task,
            language: request.language.map(str::to_owned),
            prompt: request.prompt.map(str::to_owned),
            deadline: request.deadline,
        });
        Box::pin(async move {
            match self.result {
                EngineResult::Text => Ok(Transcription {
                    text: "fixture transcript".into(),
                    segments: Vec::new(),
                    language: None,
                    task: request.task,
                }),
                EngineResult::Error => Err(SttError::Failed),
                EngineResult::Pending => std::future::pending().await,
                EngineResult::Unavailable => panic!("unavailable engine must not be called"),
            }
        })
    }
}

struct VoiceRig {
    rig: Rig,
    engine: Arc<RecordingStt>,
    channel: ChannelConfig,
    masked_snapshot: Arc<Mutex<Option<PathBuf>>>,
}

impl VoiceRig {
    async fn new(enabled: bool, result: EngineResult, seconds: f64) -> Result<Self> {
        Self::with_injection(enabled, result, seconds, true).await
    }

    async fn with_injection(
        enabled: bool,
        result: EngineResult,
        seconds: f64,
        inject_engine: bool,
    ) -> Result<Self> {
        let engine = Arc::new(RecordingStt {
            result,
            requests: Mutex::default(),
        });
        let masked_snapshot = Arc::new(Mutex::new(None));
        let adapter: Arc<dyn ChannelAdapter> = Arc::new(MemoryAdapter {
            files: Mutex::new(HashMap::from([
                ("text.txt".into(), (b"non-audio".as_slice(), "text/plain")),
                ("first.ogg".into(), (FIRST_AUDIO, "Audio/OGG")),
                ("decoder.ogg".into(), (&[42_u8; 512], "audio/ogg")),
                (
                    "second.ogg".into(),
                    (b"second audio".as_slice(), "audio/ogg"),
                ),
            ])),
            masked_snapshot: masked_snapshot.clone(),
        });
        let config = Map::from_iter([
            ("voice.enabled".into(), json!(true)),
            ("voice.stt_enabled".into(), json!(enabled)),
            ("voice.transcription_timeout_seconds".into(), json!(seconds)),
            (
                gobby_comms::attachment_send::ATTACHMENT_CAP_KEY.into(),
                json!(1024),
            ),
        ]);
        let selected = inject_engine.then(|| engine.clone() as Arc<dyn SttEngine>);
        let rig = Rig::new([adapter], selected, config).await?;
        let channel = channel("a3-voice");
        rig.seed_channel(&channel).await?;
        rig.activation.runtime().activate(&channel).await?;
        Ok(Self {
            rig,
            engine,
            channel,
            masked_snapshot,
        })
    }

    async fn send(&self, id: &str, sender: &str, files: &[&str]) -> Result<Option<CommsMessage>> {
        let mut message = envelope(id, sender);
        message.metadata.insert("voice_note".into(), json!(true));
        message.attachments = files
            .iter()
            .map(|name| InboundAttachment {
                platform_file_id: (*name).into(),
                filename: Some((*name).into()),
                content_type: None,
                media_type: None,
            })
            .collect();
        let result = self
            .rig
            .activation
            .inbound()
            .handle_verified_inbound(&self.channel.name, self.channel.id, vec![message])
            .await;
        if let Some(path) = self.masked_snapshot.lock().unwrap().take() {
            std::fs::write(path, FIRST_AUDIO)?;
        }
        result.map_err(|error| anyhow::anyhow!("deliver voice fixture: {error}"))?;
        self.rig.message(&self.channel, id).await
    }
}

#[tokio::test]
async fn telegram_voice_requires_an_injected_stt_engine() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    const DECODER_FIXTURE: &str = "GOBBY_TEST_TELEGRAM_DECODER_FIXTURE";
    if let Some(directory) = std::env::var_os(DECODER_FIXTURE) {
        let fixture = VoiceRig::with_injection(true, EngineResult::Text, 7.0, false).await?;
        let row = fixture
            .send("voice-no-engine", CHAT, &["decoder.ogg"])
            .await?
            .context("admitted voice stored without an engine")?;
        assert!(
            !Path::new(&directory).join("decoder-ran").exists(),
            "Telegram launched the fixture decoder without an injected STT engine"
        );
        assert_eq!(
            row.metadata_json["voice_transcription_status"],
            "unavailable"
        );
        assert_eq!(row.content, "fixture caption");
        return Ok(());
    }

    let directory = tempfile::tempdir()?;
    let decoder = directory.path().join("ffmpeg");
    std::fs::write(
        &decoder,
        b"#!/bin/sh\n: > \"${0%/*}/decoder-ran\"\n/bin/cat > /dev/null\nprintf '\\001\\000'\n",
    )?;
    std::fs::set_permissions(&decoder, std::fs::Permissions::from_mode(0o700))?;
    let output = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "comms_activation_operator::telegram_voice_requires_an_injected_stt_engine",
        ])
        .env("PATH", directory.path())
        .env(DECODER_FIXTURE, directory.path())
        .output()
        .await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "Telegram decoder fixture subprocess failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn voice_uses_the_selected_stt_and_admitted_bytes() -> Result<()> {
    let deadline = Duration::from_secs(7);
    let fixture = VoiceRig::new(true, EngineResult::Text, deadline.as_secs_f64()).await?;
    let before = Instant::now();
    let row = fixture
        .send("voice", CHAT, &["text.txt", "first.ogg", "second.ogg"])
        .await?
        .context("admitted voice stored")?;
    let after = Instant::now();
    assert_eq!(row.metadata_json["voice_transcription_status"], "completed");
    assert_eq!(row.metadata_json["voice_note_caption"], "fixture caption");
    assert_eq!(row.content, "fixture transcript");
    {
        let requests = fixture.engine.requests.lock().unwrap();
        let [request] = requests.as_slice() else {
            panic!("exactly one transcription request for two admitted audio files");
        };
        assert_eq!(request.audio, FIRST_AUDIO);
        assert_eq!(request.mime, "Audio/OGG");
        assert_eq!(request.task, TranscriptionTask::Transcribe);
        assert_eq!(request.language, None);
        assert_eq!(request.prompt, None);
        assert!((before + deadline..=after + deadline).contains(&request.deadline));
    }
    let missing = fixture
        .send("missing", CHAT, &["text.txt"])
        .await?
        .context("missing-audio envelope stored")?;
    assert_eq!(
        missing.metadata_json["voice_transcription_status"],
        "failed"
    );
    assert_eq!(missing.content, "fixture caption");
    assert!(
        fixture
            .send("refused", "7900", &["first.ogg"])
            .await?
            .is_none()
    );
    assert_eq!(fixture.engine.requests.lock().unwrap().len(), 1);

    for (enabled, result, status, calls) in [
        (false, EngineResult::Text, "unavailable", 0),
        (true, EngineResult::Unavailable, "unavailable", 0),
        (true, EngineResult::Error, "failed", 1),
        (true, EngineResult::Pending, "failed", 1),
    ] {
        let fixture = VoiceRig::new(enabled, result, 0.01).await?;
        let row = fixture
            .send("voice-variant", CHAT, &["first.ogg"])
            .await?
            .context("voice variant stored")?;
        assert_eq!(row.metadata_json["voice_transcription_status"], status);
        assert_eq!(row.content, "fixture caption");
        assert!(row.error.is_none());
        assert_eq!(fixture.engine.requests.lock().unwrap().len(), calls);
    }
    Ok(())
}

#[tokio::test]
async fn drain_uses_channel_start_and_session_transition() -> Result<()> {
    let rig = Rig::new(memory_adapters::<3>(), None, Map::new()).await?;
    let project = rig.project().await?;
    let other_project = rig.project().await?;
    let session = rig.session(project, "active", "codex", None).await?;
    let other_session = rig.session(other_project, "active", "codex", None).await?;
    let selected = operator_channel("a3-drain-selected", project);
    let other = operator_channel("a3-drain-other", other_project);
    rig.seed_channel(&selected).await?;
    rig.seed_channel(&other).await?;
    rig.activation.runtime().activate(&other).await?;
    let startup = rig
        .queue_reply(&selected, session, "startup", "startup delivery")
        .await?;
    let unrelated = rig
        .queue_reply(&other, other_session, "unrelated", "other delivery")
        .await?;

    let operator = rig
        .activation
        .operator_io()
        .expect("operator drain port is composed");
    operator
        .start_channel(&selected)
        .await
        .map_err(sink_failure)?;
    assert_eq!(
        *rig.actions.forwards.lock().unwrap(),
        [(selected.id, startup)]
    );
    assert!(rig.pending(&selected).await?.is_empty());
    assert_eq!(rig.pending(&other).await?, [unrelated]);
    let startup_row = store::get_message(&rig.pool, startup)
        .await?
        .context("startup row remains")?;
    assert_eq!(startup_row.session_id, Some(session));

    rig.set_status(session, "ended").await?;
    let terminal = rig
        .queue_reply(&selected, session, "terminal", "answered question")
        .await?;
    assert_eq!(rig.pending(&selected).await?, [terminal]);
    rig.set_status(session, "active").await?;
    operator
        .session_status_changed(session)
        .await
        .map_err(sink_failure)?;
    let row = store::get_message(&rig.pool, terminal)
        .await?
        .context("answer remains")?;
    assert_eq!(row.session_id, Some(session));
    assert!(row.metadata_json.get("operator_pending").is_none());
    assert_eq!(
        *rig.actions.feedback.lock().unwrap(),
        [OperatorQuestionFeedback::AlreadyResolved]
    );
    // One session's change drains every channel, other projects' included.
    let drained = [(selected.id, startup), (other.id, unrelated)];
    assert_eq!(*rig.actions.forwards.lock().unwrap(), drained);
    let forwarded: i64 = rig
        .pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM inter_session_messages WHERE id = $1",
            &[&terminal],
        )
        .await?
        .get(0);
    assert_eq!(forwarded, 0);
    assert!(rig.pending(&other).await?.is_empty());

    operator
        .session_status_changed(session)
        .await
        .map_err(sink_failure)?;
    operator
        .start_channel(&selected)
        .await
        .map_err(sink_failure)?;
    assert_eq!(
        *rig.actions.feedback.lock().unwrap(),
        [OperatorQuestionFeedback::AlreadyResolved]
    );
    assert_eq!(*rig.actions.forwards.lock().unwrap(), drained);
    assert!(rig.pending(&selected).await?.is_empty());
    assert!(rig.pending(&other).await?.is_empty());
    rig.activation.runtime().stop().await;
    Ok(())
}

fn sink_failure(error: gobby_comms::polling::SinkError) -> anyhow::Error {
    anyhow::anyhow!("{error}")
}

// Reuse the exposed owner server so the test exercises its actual tool dispatch.
struct OwnedToolServer(Mutex<Option<ToolServer>>);

impl ToolFamily for OwnedToolServer {
    fn server(&self) -> ToolServer {
        self.0.lock().unwrap().take().expect("one registration")
    }
}

fn binding_registry(operator: &dyn OperatorIo) -> Result<ToolRegistry> {
    Ok(ToolRegistry::new(vec![Box::new(OwnedToolServer(
        Mutex::new(Some(operator.attachment_tools().server())),
    ))])?)
}

fn binding_context(rig: &Rig, project: Uuid, session: Uuid) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_string()),
        project_id: Some(project.to_string()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_string(),
            user_id: Some(rig.owner.to_string()),
            project_id: project.to_string(),
        }),
        ..ToolContext::default()
    }
}

async fn bind_session(
    tools: &ToolRegistry,
    context: ToolContext,
    channel: &ChannelConfig,
    session: Uuid,
) -> Result<()> {
    let result = tools
        .call(
            "gobby-communications",
            "attach_conversation",
            context,
            json!({"channel": channel.name, "conversation_id": format!("dm:{CHAT}")}),
        )
        .await?;
    assert_eq!(result["session_id"], json!(session), "{result}");
    Ok(())
}

#[tokio::test]
async fn mirror_opens_only_the_owned_transcript() -> Result<()> {
    let rig = Rig::new(memory_adapters::<1>(), None, Map::new()).await?;
    let directory = rig.home.path().canonicalize()?.join("transcripts");
    std::fs::create_dir(&directory)?;
    let transcript = directory.join("owned.jsonl");
    let alternate = directory.join("alternate.jsonl");
    let final_link = directory.join("final-link.jsonl");
    let parent_link = directory.with_file_name("linked-transcripts");
    std::fs::write(&transcript, b"prefix\n")?;
    std::fs::write(&alternate, b"alternate\n")?;
    symlink(&transcript, &final_link)?;
    symlink(&directory, &parent_link)?;

    let project = rig.project().await?;
    let session = rig
        .session(project, "active", "codex", Some(&transcript))
        .await?;
    let foreign_project = rig.project().await?;
    let foreign_session = rig
        .session(foreign_project, "active", "codex", None)
        .await?;
    let channel = operator_channel("a3-mirror", project);
    rig.seed_channel(&channel).await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator mirror port is composed");
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;
    bind_session(
        &tools,
        binding_context(&rig, project, session),
        &channel,
        session,
    )
    .await?;

    let complete = b"prefix\nnew replay record\n";
    std::fs::write(&transcript, complete)?;
    let caller = rig.caller(project, session);
    let (mut file, offset) = operator
        .open_mirror(&caller, session, &transcript)
        .await?
        .context("authorized regular transcript")?;
    assert_eq!(offset, b"prefix\n".len() as u64);
    assert!(file.metadata()?.is_file());
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    assert!(bytes.ends_with(b"new replay record\n"));
    assert!(
        operator
            .open_mirror(
                &rig.caller(foreign_project, foreign_session),
                session,
                &transcript
            )
            .await?
            .is_none()
    );
    assert!(
        operator
            .open_mirror(&caller, session, &alternate)
            .await?
            .is_none()
    );

    for path in [final_link, parent_link.join("owned.jsonl"), directory] {
        rig.set_transcript(session, &path).await?;
        assert!(
            operator
                .open_mirror(&caller, session, &path)
                .await?
                .is_none(),
            "refuse the persisted non-confined or non-regular source {path:?}",
        );
    }
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn fallback_uses_scoped_reads_and_real_attach_admission() -> Result<()> {
    let rig = Rig::new(memory_adapters::<1>(), None, Map::new()).await?;
    let project = rig.project().await?;
    let foreign_project = rig.project().await?;
    let holder = rig.session(project, "active", "codex", None).await?;
    let successor = rig.session(project, "active", "codex", None).await?;
    let stale = rig.session(project, "ended", "codex", None).await?;
    let ineligible = rig.session(project, "active", "comms", None).await?;
    let foreign = rig
        .session(foreign_project, "active", "codex", None)
        .await?;
    let channel = operator_channel("a3-fallback", project);
    rig.seed_channel(&channel).await?;

    let operator = rig
        .activation
        .operator_io()
        .expect("operator fallback port is composed");
    let definition = "attachment-successor-fixture";
    let body = json!({
        "capabilities": ["auto_attach_operator_conversations"],
        "surfaces": [],
        "workflows": {"rule_selectors": {}}
    });
    let client = rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
         VALUES ($1, $2, $3, true, $4, 'custom')",
            &[&Uuid::new_v4(), &definition, &project, &body],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&successor, &json!({"_agent_type": definition})],
        )
        .await?;
    drop(client);
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;
    bind_session(
        &tools,
        binding_context(&rig, project, holder),
        &channel,
        holder,
    )
    .await?;
    rig.set_status(holder, "ended").await?;
    operator
        .session_status_changed(holder)
        .await
        .map_err(sink_failure)?;
    let config = rig.config(&channel).await?;
    let key = format!("dm:{CHAT}");
    assert_eq!(config["telegram_agent_targets"][&key], json!(successor));
    for refused in [holder, stale, ineligible, foreign] {
        assert_ne!(config["telegram_agent_targets"][&key], json!(refused));
    }
    let visible = tools
        .call(
            "gobby-communications",
            "list_conversation_attachments",
            binding_context(&rig, project, successor),
            json!({}),
        )
        .await?;
    assert_eq!(visible["attachments"][0]["session_id"], json!(successor));
    assert_eq!(
        visible["attachments"]
            .as_array()
            .context("attachment array")?
            .len(),
        1
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

#[derive(Default)]
struct TelegramRequests {
    calls: Vec<(String, Value)>,
    updates: VecDeque<Value>,
    rate_limit_next_send: bool,
    rate_limit_after: Option<usize>,
    lose_next_send_ack: bool,
    refuse_sends: bool,
    refuse_edits: bool,
    /// The next send is answered only after this.
    hold_next_send: Option<Arc<tokio::sync::Notify>>,
}

struct TelegramLoopback {
    root: String,
    requests: Arc<Mutex<TelegramRequests>>,
    server: JoinHandle<std::io::Result<()>>,
}

impl TelegramLoopback {
    async fn new() -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let root = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(TelegramRequests::default()));
        let router = axum::Router::new()
            .fallback(telegram_request)
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(Self {
            root,
            requests,
            server,
        })
    }

    fn config(&self) -> Map<String, Value> {
        Map::from_iter([(BASE_URL_KEY.into(), json!(self.root))])
    }

    fn calls(&self, operation: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(name, _)| name == operation)
            .map(|(_, body)| body.clone())
            .collect()
    }
}

impl Drop for TelegramLoopback {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn telegram_request(
    axum::extract::State(requests): axum::extract::State<Arc<Mutex<TelegramRequests>>>,
    uri: axum::http::Uri,
    bytes: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let name = uri.path().rsplit('/').next().unwrap_or_default();
    let body = if name == "sendVoice" {
        Value::String(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    let held = {
        let mut requests = requests.lock().unwrap();
        requests.calls.push((name.into(), body));
        (name == "sendMessage")
            .then(|| requests.hold_next_send.take())
            .flatten()
    };
    if let Some(release) = held {
        release.notified().await;
    }
    let mut requests = requests.lock().unwrap();
    if name == "sendMessage" {
        if std::mem::take(&mut requests.lose_next_send_ack) {
            return axum::http::StatusCode::OK.into_response();
        }
        let retry_after = if std::mem::take(&mut requests.rate_limit_next_send) {
            Some(0)
        } else {
            match requests.rate_limit_after.take() {
                Some(0) => Some(30),
                Some(remaining) => {
                    requests.rate_limit_after = Some(remaining - 1);
                    None
                }
                None => None,
            }
        };
        if let Some(retry_after) = retry_after {
            return (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                axum::Json(json!({
                    "ok": false,
                    "description": TOKEN,
                    "parameters": {"retry_after": retry_after},
                })),
            )
                .into_response();
        }
    }
    let result = match name {
        "getMe" => json!({"id": 42, "username": "fixture_bot"}),
        "getUpdates" => json!(requests.updates.drain(..).collect::<Vec<_>>()),
        "sendMessage" | "editMessageText"
            if (name == "sendMessage" && requests.refuse_sends)
                || (name == "editMessageText" && requests.refuse_edits) =>
        {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(json!({"ok": false, "description": "synthetic refusal"})),
            )
                .into_response();
        }
        "sendMessage" | "sendVoice" => json!({"message_id": 5000 + requests.calls.len()}),
        _ => json!(true),
    };
    axum::Json(json!({"ok": true, "result": result})).into_response()
}

fn telegram_channel(name: &str, project: Uuid) -> ChannelConfig {
    let mut channel = operator_channel(name, project);
    channel.config_json.insert("bot_token".into(), json!(TOKEN));
    channel.config_json.insert("poll_offset".into(), json!(0));
    channel.webhook_secret = Some(WEBHOOK_REFERENCE.into());
    channel
}

fn outbound(text: &str) -> OutboundMessage {
    OutboundMessage {
        platform_destination: CHAT.into(),
        content: text.into(),
        content_type: "text".into(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    }
}

struct BuilderAdmission;

impl CallbackAdmission for BuilderAdmission {
    fn admit<'a>(
        &'a self,
        _: &'a CallbackCandidate,
    ) -> BoxFut<'a, Result<Option<CallbackGrant>, StoreError>> {
        panic!("the owner must replace the builder's admission policy");
    }

    fn is_current(&self, _: &CallbackGrant) -> bool {
        panic!("the owner must replace the builder's admission policy");
    }
}

async fn press_agent_menu(
    rig: &Rig,
    channel: &ChannelConfig,
    loopback: &TelegramLoopback,
    source_action: Option<&str>,
    payload: Value,
) -> Result<()> {
    let update = agent_menu_press(rig, channel, loopback, source_action, payload).await?;
    deliver_telegram_update(rig, channel, &update).await
}

/// Sends an agent menu and returns the Telegram update that presses it, undelivered.
async fn agent_menu_press(
    rig: &Rig,
    channel: &ChannelConfig,
    loopback: &TelegramLoopback,
    source_action: Option<&str>,
    payload: Value,
) -> Result<Value> {
    let chat = json!({"id": 4200, "type": "private"});
    agent_menu_press_in(rig, channel, loopback, &chat, source_action, payload).await
}

async fn agent_menu_press_in(
    rig: &Rig,
    channel: &ChannelConfig,
    loopback: &TelegramLoopback,
    chat: &Value,
    source_action: Option<&str>,
    payload: Value,
) -> Result<Value> {
    let destination = chat["id"].to_string();
    let active = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("active Telegram")?;
    let source = Uuid::new_v4();
    let mut message = outbound("Fixture agent menu");
    message.platform_destination.clone_from(&destination);
    message.id = Some(source.to_string());
    message.metadata = Map::from_iter([
        ("callback_action".into(), json!("agent_target")),
        (
            "inline_keyboard".into(),
            json!([[{"text": "Select", "value": payload.to_string()}]]),
        ),
        ("agent_channel_id".into(), json!(channel.id)),
        (
            "callback_project_id".into(),
            channel.config_json["operator_project_id"].clone(),
        ),
    ]);
    let platform_id = active
        .adapter
        .outbound(&message)
        .await?
        .context("menu delivered")?;
    if let Some(action) = source_action {
        let metadata = json!({
            "platform_destination": destination,
            "chat_id": destination,
            "callback_action": action,
            "agent_channel_id": channel.id,
        });
        rig.pool
            .get()
            .await?
            .execute(
                "INSERT INTO comms_messages \
             (id, channel_id, direction, content, platform_message_id, status, metadata_json) \
             VALUES ($1, $2, 'outbound', 'fixture agent menu', $3, 'sent', $4)",
                &[&source, &channel.id, &platform_id, &metadata],
            )
            .await?;
    }
    let calls = loopback.calls("sendMessage");
    let token = calls
        .last()
        .and_then(|body| body["reply_markup"]["inline_keyboard"][0][0]["callback_data"].as_str())
        .context("recorded agent menu token")?;
    let menu_id: i64 = platform_id.parse()?;
    Ok(json!({
        "update_id": menu_id + 10_000,
        "callback_query": {
            "id": format!("agent-menu-{menu_id}"),
            "from": {"id": 4200},
            "message": {"message_id": menu_id, "chat": chat},
            "data": token,
        },
    }))
}

async fn deliver_telegram_update(rig: &Rig, channel: &ChannelConfig, update: &Value) -> Result<()> {
    let selected = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("selected adapter")?;
    let bytes = serde_json::to_vec(update)?;
    let headers = [(
        "x-telegram-bot-api-secret-token".to_owned(),
        WEBHOOK_SECRET.to_owned(),
    )];
    let messages = selected
        .adapter
        .inbound(InboundDelivery::Pushed {
            payload: &bytes,
            headers: &headers,
        })
        .await?;
    let handled = rig
        .activation
        .inbound()
        .handle_verified_inbound(&channel.name, channel.id, messages)
        .await
        .map_err(sink_failure)?;
    selected.adapter.acknowledge(&handled).await?;
    Ok(())
}

async fn assert_displaced_config_write(
    rig: &Rig,
    operator: &dyn OperatorIo,
    channel: &ChannelConfig,
) -> Result<()> {
    let mut locker = rig.pool.get().await?;
    let parent_pid: i32 = locker
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let tx = locker.transaction().await?;
    tx.query_one(
        "SELECT id FROM comms_channels WHERE id = $1 FOR UPDATE",
        &[&channel.id],
    )
    .await?;
    let writer = operator.channel_config_writer();
    let old = channel.id;
    let write = tokio::spawn(async move {
        writer
            .update(old, Map::from_iter([("poll_offset".into(), json!(98))]))
            .await
    });
    let observer = rig.pool.get().await?;
    tokio::time::timeout(WAIT, async {
        loop {
            let blocked: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&parent_pid],
                )
                .await?
                .get(0);
            if blocked {
                return Ok::<(), tokio_postgres::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("writer waiting for the selected row")??;
    let mut replacement = channel.clone();
    replacement.id = Uuid::new_v4();
    replacement
        .config_json
        .insert("poll_offset".into(), json!(12));
    replacement
        .config_json
        .insert("fixture_setting".into(), json!("replacement only"));
    let replacement_config = Value::Object(replacement.config_json.clone());
    tx.execute(
        "UPDATE comms_channels SET name = $2 WHERE id = $1",
        &[&old, &format!("retired-{old}")],
    )
    .await?;
    tx.execute(
        "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json, webhook_secret) \
         VALUES ($1, 'telegram', $2, true, $3, $4)",
        &[
            &replacement.id,
            &replacement.name,
            &replacement_config,
            &replacement.webhook_secret,
        ],
    )
    .await?;
    let previous = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("old adapter selected")?;
    rig.activation.runtime().activate(&replacement).await?;
    let displaced = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("replacement active")?;
    assert_eq!(displaced.config.id, replacement.id);
    assert!(!Arc::ptr_eq(&displaced.adapter, &previous.adapter));
    tx.commit().await?;
    tokio::time::timeout(WAIT, write)
        .await
        .context("finish stale write")???;
    let active = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("replacement survives")?;
    assert!(Arc::ptr_eq(&active.adapter, &displaced.adapter));
    assert_eq!(active.config.config_json, displaced.config.config_json);
    assert_eq!(rig.config(&replacement).await?, replacement_config);
    assert_eq!(rig.config(channel).await?["poll_offset"], json!(98));
    Ok(())
}

#[tokio::test]
async fn bindings_scope_reads_and_keep_cache_consistent() -> Result<()> {
    let loopback = TelegramLoopback::new().await?;
    let root = loopback.root.clone();
    let rig = Rig::with_operator_inputs(
        [],
        loopback.config(),
        OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&root, writer)
                    .with_callback_admission(Arc::new(BuilderAdmission))
            })),
        },
    )
    .await?;
    let project = rig.project().await?;
    let foreign_project = rig.project().await?;
    let transcript = rig.home.path().canonicalize()?.join("binding.jsonl");
    std::fs::write(&transcript, b"existing transcript\n")?;
    let holder = rig
        .session(project, "active", "codex", Some(&transcript))
        .await?;
    let successor = rig.session(project, "active", "codex", None).await?;
    let untrusted_seat = rig.session(project, "active", "codex", None).await?;
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET agent_depth = 1 WHERE id = $1",
            &[&untrusted_seat],
        )
        .await?;
    let foreign = rig
        .session(foreign_project, "active", "codex", None)
        .await?;
    let channel = telegram_channel("a3-bindings", project);
    rig.seed_channel(&channel).await?;

    let operator = rig
        .activation
        .operator_io()
        .expect("operator binding tools are composed");
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;
    bind_session(
        &tools,
        binding_context(&rig, project, holder),
        &channel,
        holder,
    )
    .await?;
    for (project, session, expected) in [
        (project, holder, vec![json!(holder)]),
        (foreign_project, foreign, Vec::new()),
    ] {
        let listed = tools
            .call(
                "gobby-communications",
                "list_conversation_attachments",
                binding_context(&rig, project, session),
                json!({}),
            )
            .await?;
        let holders: Vec<_> = listed["attachments"]
            .as_array()
            .context("scoped list")?
            .iter()
            .map(|item| item["session_id"].clone())
            .collect();
        assert_eq!(holders, expected);
    }
    let original = rig.config(&channel).await?;
    let selection = |channel: Uuid, session: Value| json!({"op": "set", "channel_id": channel, "session_id": session});
    let valid_payload = selection(channel.id, json!(successor));
    deliver_telegram_update(
        &rig,
        &channel,
        &json!({
            "update_id": 901,
            "message": {"message_id": 901, "chat": {"id": 4200, "type": "private"},
                "from": {"id": 4200}, "text": format!("/agent {successor}")},
        }),
    )
    .await?;
    assert_eq!(rig.config(&channel).await?, original);
    for (source, payload, feedback) in [
        (None, valid_payload.clone(), "This agent menu is invalid."),
        (
            Some("other"),
            valid_payload.clone(),
            "This agent menu is invalid.",
        ),
        (
            Some("agent_target"),
            selection(Uuid::new_v4(), json!(successor)),
            "This agent choice is invalid.",
        ),
        (
            Some("agent_target"),
            selection(channel.id, json!("invalid-id")),
            "This agent choice is invalid.",
        ),
        (
            Some("agent_target"),
            selection(channel.id, json!(untrusted_seat)),
            "This agent is no longer running.",
        ),
    ] {
        let before = loopback.requests.lock().unwrap().calls.len();
        press_agent_menu(&rig, &channel, &loopback, source, payload).await?;
        assert_eq!(rig.config(&channel).await?, original);
        assert!(
            loopback.requests.lock().unwrap().calls[before..]
                .iter()
                .any(|(_, body)| body["text"] == feedback),
            "expected refusal feedback: {feedback}",
        );
    }

    let caller = rig.caller(project, holder);
    let (_, offset) = operator
        .open_mirror(&caller, holder, &transcript)
        .await?
        .context("holder offset before refused commit")?;
    let active = || {
        rig.activation
            .runtime()
            .active_channel(&channel.name)
            .expect("channel active")
    };
    let before_failure = active();
    fixture_schema_change(&rig, format!(
        "ALTER TABLE comms_channels ADD CONSTRAINT a3_refuse_target CHECK \
         (id <> '{}'::uuid OR config_json #>> '{{telegram_agent_targets,dm:{CHAT}}}' IS DISTINCT FROM '{successor}')",
        channel.id,
    )).await?;
    press_agent_menu(
        &rig,
        &channel,
        &loopback,
        Some("agent_target"),
        valid_payload.clone(),
    )
    .await?;
    assert_eq!(rig.config(&channel).await?, original);
    let after_failure = active();
    assert_eq!(
        after_failure.config.config_json,
        before_failure.config.config_json
    );
    assert!(Arc::ptr_eq(&after_failure.adapter, &before_failure.adapter));
    let (_, failed_offset) = operator
        .open_mirror(&caller, holder, &transcript)
        .await?
        .context("failed write leaves holder offset available")?;
    assert_eq!(failed_offset, offset);
    fixture_schema_change(
        &rig,
        "ALTER TABLE comms_channels DROP CONSTRAINT a3_refuse_target".to_owned(),
    )
    .await?;

    press_agent_menu(
        &rig,
        &channel,
        &loopback,
        Some("agent_target"),
        valid_payload,
    )
    .await?;
    let target = format!("dm:{CHAT}");
    let mut expected = original;
    expected["telegram_agent_targets"][&target] = json!(successor);
    // The holder's start goes with the switch; the successor has no transcript to start from.
    expected["telegram_agent_target_starts"]
        .as_object_mut()
        .context("starts before the switch")?
        .remove(&target)
        .context("holder start before the switch")?;
    assert_eq!(rig.config(&channel).await?, expected);
    let successful = active();
    assert_eq!(
        successful.config.config_json["telegram_agent_targets"][&target],
        json!(successor)
    );
    assert!(Arc::ptr_eq(&successful.adapter, &before_failure.adapter));
    let mut expected_active = before_failure.config.config_json;
    expected_active["telegram_agent_targets"] = expected["telegram_agent_targets"].clone();
    assert_eq!(successful.config.config_json, expected_active);
    assert_displaced_config_write(&rig, operator, &channel).await?;
    rig.activation.runtime().stop().await;
    Ok(())
}

async fn fixture_schema_change(rig: &Rig, sql: String) -> Result<()> {
    let url = rig.database.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut client = gobby_core::postgres::connect_readwrite_without_grant(&url)?;
        client.batch_execute(&sql)?;
        Ok(())
    })
    .await?
}

struct TraceBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for TraceBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn telegram_config_writeback_and_rate_limit_reach_live_owner() -> Result<()> {
    let loopback = TelegramLoopback::new().await?;
    let supplied = Arc::new(Mutex::new(None::<Arc<dyn ChannelConfigWriter>>));
    let factory_writer = supplied.clone();
    let root = loopback.root.clone();
    let rig = Rig::with_operator_inputs(
        [],
        loopback.config(),
        OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                *factory_writer.lock().unwrap() = Some(writer.clone());
                TelegramAdapter::with_api_root(&root, writer)
            })),
        },
    )
    .await?;
    let project = rig.project().await?;
    let channel = telegram_channel("a3-telegram-writer", project);
    rig.seed_channel(&channel).await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator writer port is composed");
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    assert!(Arc::ptr_eq(
        supplied
            .lock()
            .unwrap()
            .as_ref()
            .context("factory received the writer")?,
        &operator.channel_config_writer(),
    ));
    let selected = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("loopback adapter is active")?;
    assert_eq!(selected.config.id, channel.id);
    assert_eq!(selected.config.config_json["poll_offset"], json!(0));

    loopback.requests.lock().unwrap().updates.push_back(json!({
        "update_id": 70,
        "message_reaction": {
            "message_id": 620,
            "chat": {"id": 4200, "type": "private"},
            "user": {"id": 4200},
            "old_reaction": [],
            "new_reaction": [{"type": "emoji", "emoji": "👍"}],
        },
    }));
    let observed = selected.adapter.inbound(InboundDelivery::Poll).await?;
    let [reaction] = observed.as_slice() else {
        panic!("one ordinary reaction must come from the active adapter");
    };
    assert_eq!(reaction.content_type, "reaction");
    for _ in 0..2 {
        let stored = rig
            .activation
            .inbound()
            .handle_verified_inbound(&channel.name, channel.id, observed.clone())
            .await
            .map_err(sink_failure)?;
        selected.adapter.acknowledge(&stored).await?;
    }
    let row = rig
        .message(
            &channel,
            reaction
                .platform_message_id
                .as_deref()
                .context("reaction id")?,
        )
        .await?
        .context("durable reaction")?;
    assert_eq!(row.content_type, "reaction");
    assert_eq!(row.metadata_json["reaction_target_message_id"], "620");
    assert!(row.metadata_json.get("callback_decision_id").is_none());
    assert_eq!(*rig.actions.events.lock().unwrap(), [row.id]);
    assert!(rig.actions.forwards.lock().unwrap().is_empty());
    assert!(loopback.calls("answerCallbackQuery").is_empty());
    assert_eq!(rig.config(&channel).await?["poll_offset"], json!(71));
    let live = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("same live adapter")?;
    assert!(Arc::ptr_eq(&live.adapter, &selected.adapter));
    assert_eq!(live.config.config_json["poll_offset"], json!(71));
    assert_eq!(
        live.config.config_json["fixture_setting"],
        "preserve this setting"
    );

    loopback.requests.lock().unwrap().rate_limit_next_send = true;
    let traces = Arc::new(Mutex::new(Vec::new()));
    let capture = traces.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || TraceBuffer(capture.clone()))
        .finish();
    let message = outbound("fixture rate-limit request");
    assert!(
        selected
            .adapter
            .outbound(&message)
            .with_subscriber(subscriber)
            .await?
            .is_some()
    );
    assert_eq!(
        loopback.calls("sendMessage").len(),
        2,
        "one 429 and one retry"
    );
    let traces = String::from_utf8(traces.lock().unwrap().clone())?;
    let events: Vec<_> = traces
        .lines()
        .filter(|line| line.contains("Telegram rate limited a call"))
        .collect();
    assert_eq!(events.len(), 1);
    assert!(events[0].contains("wait_seconds"));
    for private in [
        TOKEN,
        WEBHOOK_SECRET,
        "bot_token",
        "fixture_setting",
        "preserve this setting",
    ] {
        assert!(
            !traces.contains(private),
            "rate-limit logs contain credential or settings data"
        );
    }
    rig.activation.runtime().stop().await;
    Ok(())
}

/// The wildcard capability passes restriction checks, but Python attaches a seat by itself only
/// when its definition names the switch.
#[tokio::test]
async fn fallback_skips_ineligible_definitions_and_preserves_store_failure() -> Result<()> {
    let rig = Rig::new(memory_adapters::<1>(), None, Map::new()).await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator fallback failure handling is composed");
    let project = rig.project().await?;
    let holder = rig.session(project, "active", "codex", None).await?;
    let invalid = rig.session(project, "active", "codex", None).await?;
    let wildcard = rig.session(project, "active", "codex", None).await?;
    let successor = rig.session(project, "active", "codex", None).await?;
    let channel = operator_channel("a3-fallback-invalid-definition", project);
    rig.seed_channel(&channel).await?;
    let client = rig.pool.get().await?;
    let named = "auto_attach_operator_conversations";
    for (session, name, description, capability) in [
        (invalid, "invalid-definition-fixture", json!({}), named),
        (wildcard, "wildcard-definition-fixture", Value::Null, "*"),
        (successor, "eligible-definition-fixture", Value::Null, named),
    ] {
        let body = json!({
            "description": description,
            "capabilities": [capability],
            "surfaces": [],
            "workflows": {"rule_selectors": {}}
        });
        client.execute(
            "INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
             VALUES ($1, $2, $3, true, $4, 'custom')",
            &[&Uuid::new_v4(), &name, &project, &body],
        ).await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&session, &json!({"_agent_type": name})],
            )
            .await?;
    }
    client
        .execute(
            "UPDATE sessions SET updated_at = CASE WHEN id = $1 THEN CURRENT_TIMESTAMP
         - INTERVAL '1 hour' ELSE CURRENT_TIMESTAMP END WHERE id IN ($1, $2, $3)",
            &[&successor, &invalid, &wildcard],
        )
        .await?;
    drop(client);

    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    bind_session(
        &binding_registry(operator)?,
        binding_context(&rig, project, holder),
        &channel,
        holder,
    )
    .await?;
    rig.set_status(holder, "ended").await?;
    let destination = format!("dm:{CHAT}");

    let traces = Arc::new(Mutex::new(Vec::new()));
    let capture = traces.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || TraceBuffer(capture.clone()))
        .finish();
    fixture_schema_change(
        &rig,
        "ALTER TABLE agent_definitions RENAME TO a3_unavailable_definitions".to_owned(),
    )
    .await?;
    let failed_lookup = operator
        .session_status_changed(holder)
        .with_subscriber(subscriber)
        .await;
    fixture_schema_change(
        &rig,
        "ALTER TABLE a3_unavailable_definitions RENAME TO agent_definitions".to_owned(),
    )
    .await?;
    failed_lookup.map_err(sink_failure)?;
    let traces = String::from_utf8(traces.lock().unwrap().clone())?;
    assert!(traces.lines().any(|line| {
        line.contains("failed to reconcile Telegram targets")
            && line.contains("error_kind=\"store\"")
    }));
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"][&destination],
        json!(holder)
    );

    operator
        .session_status_changed(holder)
        .await
        .map_err(sink_failure)?;
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"][&destination],
        json!(successor)
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

/// Polls until `condition`, a query over `pid`, answers true.
async fn wait_for_lock_state(rig: &Rig, condition: &str, pid: i32) -> Result<()> {
    let observer = rig.pool.get().await?;
    tokio::time::timeout(WAIT, async {
        while !observer
            .query_one(condition, &[&pid])
            .await?
            .get::<_, bool>(0)
        {
            tokio::task::yield_now().await;
        }
        Ok::<(), tokio_postgres::Error>(())
    })
    .await
    .context("the expected database lock wait")??;
    Ok(())
}

/// Waits until a backend waits for a lock behind `holder`.
async fn wait_until_blocks(rig: &Rig, holder: i32) -> Result<()> {
    let condition = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
         WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))";
    wait_for_lock_state(rig, condition, holder).await
}

async fn backend_pid(client: &tokio_postgres::Client) -> Result<i32> {
    Ok(client
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0))
}

#[tokio::test]
async fn agent_menu_refuses_a_channel_replaced_after_approval() -> Result<()> {
    const INSERT_GATE: i64 = 5349;
    let loopback = TelegramLoopback::new().await?;
    let root = loopback.root.clone();
    let rig = Rig::with_operator_inputs(
        [],
        loopback.config(),
        OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&root, writer)
            })),
        },
    )
    .await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator menu switch port is composed");
    let project = rig.project().await?;
    let successor = rig.session(project, "active", "codex", None).await?;
    let channel = telegram_channel("a3-menu-replaced", project);
    rig.seed_channel(&channel).await?;
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;

    // The menu handler runs before and after the inbound insert. Stopping in the insert
    // separates the two. The trigger's name sorts after the foreign-key triggers, so the
    // insert already holds its lock on comms_channels when it stops.
    fixture_schema_change(
        &rig,
        format!(
            "CREATE FUNCTION a3_hold_inbound() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM pg_advisory_xact_lock({INSERT_GATE}); RETURN NULL; END $$; \
             CREATE TRIGGER a3_hold_inbound AFTER INSERT ON comms_messages \
             FOR EACH ROW WHEN (NEW.direction = 'inbound') EXECUTE FUNCTION a3_hold_inbound()"
        ),
    )
    .await?;
    let gate = rig.pool.get().await?;
    let gate_pid = backend_pid(&gate).await?;
    gate.execute("SELECT pg_advisory_lock($1)", &[&INSERT_GATE])
        .await?;

    let mut replacement = channel.clone();
    replacement.id = Uuid::new_v4();
    let replacement_config = Value::Object(replacement.config_json.clone());
    let payload = json!({"op": "set", "channel_id": channel.id, "session_id": successor});
    let mut locker = rig.pool.get().await?;
    let locker_pid = backend_pid(&locker).await?;
    let press = press_agent_menu(&rig, &channel, &loopback, Some("agent_target"), payload);
    tokio::pin!(press);
    let replace = async {
        wait_until_blocks(&rig, gate_pid).await?;
        let tx = locker.transaction().await?;
        tokio::try_join!(
            async {
                tx.batch_execute("LOCK TABLE comms_channels IN ACCESS EXCLUSIVE MODE")
                    .await?;
                Ok::<(), anyhow::Error>(())
            },
            async {
                let queued = "SELECT cardinality(pg_blocking_pids($1)) > 0";
                wait_for_lock_state(&rig, queued, locker_pid).await?;
                gate.execute("SELECT pg_advisory_unlock($1)", &[&INSERT_GATE])
                    .await?;
                Ok(())
            },
        )?;
        // The approved press has reached its first channel access after the check.
        wait_until_blocks(&rig, locker_pid).await?;
        tx.execute(
            "UPDATE comms_channels SET name = $2 WHERE id = $1",
            &[&channel.id, &format!("retired-{}", channel.id)],
        )
        .await?;
        tx.execute(
            "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json, webhook_secret) \
             VALUES ($1, 'telegram', $2, true, $3, $4)",
            &[
                &replacement.id,
                &replacement.name,
                &replacement_config,
                &replacement.webhook_secret,
            ],
        )
        .await?;
        tokio::time::timeout(WAIT, rig.activation.runtime().activate(&replacement))
            .await
            .context("activate the replacement")??;
        Ok::<_, anyhow::Error>(tx)
    };
    let tx = tokio::select! {
        tx = replace => tx?,
        pressed = &mut press => {
            panic!("the menu press finished before the replacement: {pressed:?}")
        }
    };
    tx.commit().await?;
    // The displaced adapter is disconnected, so only the press's completion is required.
    drop(
        tokio::time::timeout(WAIT, press)
            .await
            .context("finish the displaced press")?,
    );

    assert_eq!(
        rig.config(&replacement).await?,
        replacement_config,
        "the replacement must not receive the displaced selection"
    );
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"],
        json!({}),
        "the displaced channel must keep its stored targets"
    );
    let active = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("replacement active")?;
    assert_eq!(active.config.id, replacement.id);
    assert_eq!(
        active.config.config_json["telegram_agent_targets"],
        json!({})
    );
    let listed = tools
        .call(
            "gobby-communications",
            "list_conversation_attachments",
            binding_context(&rig, project, successor),
            json!({}),
        )
        .await?;
    assert_eq!(listed["attachments"], json!([]), "{listed}");
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn rejected_target_write_keeps_the_successor_mirror_offset() -> Result<()> {
    let rig = Rig::new(memory_adapters::<2>(), None, Map::new()).await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator mirror rollback port is composed");
    let transcript = rig.home.path().canonicalize()?.join("successor.jsonl");
    let attached = b"attached here\n";
    std::fs::write(&transcript, attached)?;
    let project = rig.project().await?;
    let session = rig
        .session(project, "active", "codex", Some(&transcript))
        .await?;
    let channel = operator_channel("a3-mirror-rollback", project);
    rig.seed_channel(&channel).await?;
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;
    let context = || binding_context(&rig, project, session);
    let conversation = format!("dm:{CHAT}");
    let arguments = json!({"channel": channel.name, "conversation_id": conversation});
    bind_session(&tools, context(), &channel, session).await?;
    let start = rig.config(&channel).await?["telegram_agent_target_starts"][&conversation].clone();
    assert_eq!(
        start["offset"],
        attached.len(),
        "the attachment's own start"
    );
    let detached = tools
        .call(
            "gobby-communications",
            "detach_conversation",
            context(),
            arguments.clone(),
        )
        .await?;
    assert_ne!(detached["success"], json!(false), "{detached}");
    let before = rig.config(&channel).await?;
    assert_eq!(before["telegram_agent_targets"], json!({}));

    std::fs::write(&transcript, b"attached here\nwritten while detached\n")?;
    fixture_schema_change(&rig, format!(
        "ALTER TABLE comms_channels ADD CONSTRAINT a3_refuse_target CHECK \
         (id <> '{}'::uuid OR config_json #>> '{{telegram_agent_targets,{conversation}}}' IS DISTINCT FROM '{session}')",
        channel.id,
    )).await?;
    let refused = tools
        .call(
            "gobby-communications",
            "attach_conversation",
            context(),
            arguments,
        )
        .await?;
    assert_eq!(refused["success"], json!(false), "{refused}");
    assert_eq!(rig.config(&channel).await?, before);
    fixture_schema_change(
        &rig,
        "ALTER TABLE comms_channels DROP CONSTRAINT a3_refuse_target".to_owned(),
    )
    .await?;

    // A target restored with its start becomes the holder without measuring the transcript
    // again, and nothing remembered from before the restore counts.
    let targets = json!({
        "telegram_agent_targets": {conversation.as_str(): session},
        "telegram_agent_target_starts": {conversation.as_str(): start},
    });
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE comms_channels SET config_json = config_json || $2 WHERE id = $1",
            &[&channel.id, &targets],
        )
        .await?;
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    let (_, offset) = operator
        .open_mirror(&rig.caller(project, session), session, &transcript)
        .await?
        .context("restored holder has its transcript")?;
    assert_eq!(
        offset,
        attached.len() as u64,
        "a refused target write must keep the session's prior mirror offset"
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

/// Polls without delivering anything and publishes how often it was polled.
struct PollProbe(tokio::sync::watch::Sender<usize>);

impl ChannelAdapter for PollProbe {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        true
    }

    fn connect<'a>(&'a self, _: &'a ChannelConfig, _: &'a dyn SecretLookup) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        self.0.send_modify(|polls| *polls += 1);
        Box::pin(async { Ok(Vec::new()) })
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("the fixture does not send files")
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("the fixture does not receive files")
    }
}

#[tokio::test]
async fn startup_reconciles_ended_targets_before_polling() -> Result<()> {
    let (sender, mut polls) = tokio::sync::watch::channel(0_usize);
    let adapter: Arc<dyn ChannelAdapter> = Arc::new(PollProbe(sender));
    let rig = Rig::new([adapter], None, Map::new()).await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator startup port is composed");
    let project = rig.project().await?;
    let ended = rig.session(project, "ended", "codex", None).await?;
    let successor = rig.session(project, "active", "codex", None).await?;
    let definition = "startup-successor-fixture";
    let body = json!({
        "capabilities": ["auto_attach_operator_conversations"],
        "surfaces": [],
        "workflows": {"rule_selectors": {}}
    });
    let client = rig.pool.get().await?;
    client
        .execute(
            "INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
         VALUES ($1, $2, $3, true, $4, 'custom')",
            &[&Uuid::new_v4(), &definition, &project, &body],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&successor, &json!({"_agent_type": definition})],
        )
        .await?;
    drop(client);
    let conversation = format!("dm:{CHAT}");
    let mut channel = operator_channel("a3-startup-order", project);
    channel.config_json.insert(
        "telegram_agent_targets".into(),
        json!({conversation.as_str(): ended}),
    );
    rig.seed_channel(&channel).await?;

    // This lock stops the reconcile's update, and lets reads and foreign-key checks through.
    let mut locker = rig.pool.get().await?;
    let locker_pid = backend_pid(&locker).await?;
    let tx = locker.transaction().await?;
    tx.query_one(
        "SELECT id FROM comms_channels WHERE id = $1 FOR NO KEY UPDATE",
        &[&channel.id],
    )
    .await?;
    let mut start = operator.start_channel(&channel);
    let reconciling = tokio::select! {
        blocked = wait_until_blocks(&rig, locker_pid) => {
            blocked?;
            true
        }
        started = &mut start => {
            started.map_err(sink_failure)?;
            false
        }
    };
    assert!(
        reconciling,
        "startup finished without reconciling the ended target"
    );
    // A started poll loop is registered at once, even if its first poll has not run yet.
    let runtime = rig.activation.runtime();
    assert_eq!(
        runtime
            .active_channel(&channel.name)
            .map(|active| active.config.id),
        Some(channel.id)
    );
    let blocked = runtime.channel_status(&channel.name).await?;
    assert_eq!(
        (&blocked["active"], &blocked["is_polling"]),
        (&json!(true), &json!(false)),
        "the poll loop was registered before the ended target was reconciled"
    );
    assert_eq!(
        *polls.borrow(),
        0,
        "polling started before the ended target was reconciled"
    );
    tx.commit().await?;
    tokio::time::timeout(WAIT, start)
        .await
        .context("finish startup")?
        .map_err(sink_failure)?;
    let started = runtime.channel_status(&channel.name).await?;
    assert_eq!(
        started["is_polling"],
        json!(true),
        "startup must leave the channel polling"
    );
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"][&conversation],
        json!(successor)
    );
    tokio::time::timeout(WAIT, polls.wait_for(|polls| *polls > 0))
        .await
        .context("first poll after startup")??;
    rig.activation.runtime().stop().await;
    Ok(())
}

/// Polls without delivering anything and publishes its `(polls, disconnects)`. The sender
/// closes when the adapter is dropped, so no poll loop or runtime entry can still hold it.
struct LifecycleProbe(tokio::sync::watch::Sender<(usize, usize)>);

type Lifecycle = tokio::sync::watch::Receiver<(usize, usize)>;

fn lifecycle_probe() -> (Arc<dyn ChannelAdapter>, Lifecycle) {
    let (sender, lifecycle) = tokio::sync::watch::channel((0, 0));
    (Arc::new(LifecycleProbe(sender)), lifecycle)
}

impl ChannelAdapter for LifecycleProbe {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        true
    }

    fn connect<'a>(&'a self, _: &'a ChannelConfig, _: &'a dyn SecretLookup) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async {
            self.0.send_modify(|(_, disconnects)| *disconnects += 1);
            Ok(())
        })
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        self.0.send_modify(|(polls, _)| *polls += 1);
        Box::pin(async { Ok(Vec::new()) })
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("the fixture does not send files")
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("the fixture does not receive files")
    }
}

/// Waits until the adapter is dropped, then answers its final `(polls, disconnects)`.
async fn released(lifecycle: &mut Lifecycle) -> Result<(usize, usize)> {
    tokio::time::timeout(WAIT, async { while lifecycle.changed().await.is_ok() {} })
        .await
        .context("the interrupted adapter is still held")?;
    Ok(*lifecycle.borrow())
}

/// Seeds a channel whose one stored target is an ended session without a successor.
async fn ended_target_channel(rig: &Rig, name: &str) -> Result<ChannelConfig> {
    let project = rig.project().await?;
    let ended = rig.session(project, "ended", "codex", None).await?;
    let mut channel = operator_channel(name, project);
    channel.config_json.insert(
        "telegram_agent_targets".into(),
        json!({format!("dm:{CHAT}"): ended}),
    );
    rig.seed_channel(&channel).await?;
    Ok(channel)
}

/// Runs `start` until its reconcile waits for the channel row that `holder` has locked.
async fn block_startup(
    rig: &Rig,
    start: &mut BoxFut<'_, Result<(), gobby_comms::polling::SinkError>>,
    holder: i32,
) -> Result<()> {
    tokio::select! {
        blocked = wait_until_blocks(rig, holder) => blocked,
        started = start => {
            panic!("startup finished without reconciling the ended target: {started:?}")
        }
    }
}

/// The F3 witness: the blocked startup has published exactly this channel and has not
/// registered its poll. No adapter reference outlives the check.
async fn assert_published_unpolled(
    runtime: &gobby_comms::runtime::ChannelRuntime,
    channel: &ChannelConfig,
) -> Result<()> {
    assert_eq!(
        runtime
            .active_channel(&channel.name)
            .map(|active| active.config.id),
        Some(channel.id),
        "the blocked startup must already have published the channel"
    );
    let blocked = runtime.channel_status(&channel.name).await?;
    assert_eq!(
        (&blocked["active"], &blocked["is_polling"]),
        (&json!(true), &json!(false)),
        "the blocked startup must not have registered its poll"
    );
    Ok(())
}

const HOLD_CHANNEL_ROW: &str = "SELECT id FROM comms_channels WHERE id = $1 FOR NO KEY UPDATE";

#[tokio::test]
async fn dropped_startup_leaves_no_active_channel() -> Result<()> {
    let (dropped, mut dropped_lifecycle) = lifecycle_probe();
    let (restarted, mut restarted_lifecycle) = lifecycle_probe();
    let rig = Rig::new([dropped, restarted], None, Map::new()).await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator dropped startup port is composed");
    let runtime = rig.activation.runtime();
    let channel = ended_target_channel(&rig, "a3-startup-dropped").await?;
    let mut locker = rig.pool.get().await?;
    let locker_pid = backend_pid(&locker).await?;
    let tx = locker.transaction().await?;
    tx.query_one(HOLD_CHANNEL_ROW, &[&channel.id]).await?;

    let mut start = operator.start_channel(&channel);
    block_startup(&rig, &mut start, locker_pid).await?;
    assert_published_unpolled(runtime, &channel).await?;
    drop(start);
    assert!(
        runtime.active_channel(&channel.name).is_none(),
        "a dropped startup must not leave its channel active"
    );
    tx.commit().await?;
    assert_eq!(
        released(&mut dropped_lifecycle).await?,
        (0, 1),
        "a dropped startup must disconnect its adapter once and never poll it"
    );

    tokio::time::timeout(WAIT, operator.start_channel(&channel))
        .await
        .context("start the channel again")?
        .map_err(sink_failure)?;
    assert_eq!(
        runtime.channel_status(&channel.name).await?["is_polling"],
        json!(true),
        "the channel must poll after a second startup"
    );
    tokio::time::timeout(WAIT, restarted_lifecycle.wait_for(|(polls, _)| *polls > 0))
        .await
        .context("first poll after the second startup")??;
    runtime.stop().await;
    Ok(())
}

#[tokio::test]
async fn deactivation_overtakes_a_blocked_startup() -> Result<()> {
    let (adapter, mut lifecycle) = lifecycle_probe();
    let rig = Rig::new([adapter], None, Map::new()).await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator deactivated startup port is composed");
    let runtime = rig.activation.runtime();
    let channel = ended_target_channel(&rig, "a3-startup-deactivated").await?;
    let mut locker = rig.pool.get().await?;
    let locker_pid = backend_pid(&locker).await?;
    let tx = locker.transaction().await?;
    tx.query_one(HOLD_CHANNEL_ROW, &[&channel.id]).await?;

    let mut start = operator.start_channel(&channel);
    block_startup(&rig, &mut start, locker_pid).await?;
    assert_published_unpolled(runtime, &channel).await?;
    // `start` is not polled here, so a transition lock held by its reconcile stays held.
    tokio::time::timeout(WAIT, runtime.deactivate(&channel.name, Some(&channel)))
        .await
        .context("deactivate while the reconcile is blocked")?;
    assert!(
        runtime.active_channel(&channel.name).is_none(),
        "the deactivated channel must not stay active"
    );
    tx.commit().await?;
    let superseded = tokio::time::timeout(WAIT, start)
        .await
        .context("finish the overtaken startup")?
        .expect_err("an overtaken startup must not succeed");
    assert_eq!(
        superseded.downcast_ref::<gobby_comms::runtime::ActivationError>(),
        Some(&gobby_comms::runtime::ActivationError::Superseded),
        "{superseded}"
    );
    assert!(
        runtime.active_channel(&channel.name).is_none(),
        "an overtaken startup must not reactivate its channel"
    );
    assert_eq!(
        released(&mut lifecycle).await?,
        (0, 1),
        "an overtaken startup must disconnect its adapter once and never poll it"
    );
    runtime.stop().await;
    Ok(())
}

/// Refuses every connect as a platform outage, so the activation schedules its retry.
struct TransientConnect;

impl ChannelAdapter for TransientConnect {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        true
    }

    fn connect<'a>(&'a self, _: &'a ChannelConfig, _: &'a dyn SecretLookup) -> AdapterCall<'a, ()> {
        Box::pin(async {
            Err(gobby_comms::adapter::AdapterError::Transient(
                "fixture outage".into(),
            ))
        })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        panic!("a refused connect is never polled")
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        panic!("a refused connect is never polled")
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        panic!("a refused connect sends nothing")
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("a refused connect sends nothing")
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("a refused connect receives nothing")
    }
}

#[tokio::test]
async fn retry_deactivation_overtakes_a_blocked_reconcile() -> Result<()> {
    let (retried, mut lifecycle) = lifecycle_probe();
    let refused: Arc<dyn ChannelAdapter> = Arc::new(TransientConnect);
    let rig = Rig::new([refused, retried], None, Map::new()).await?;
    rig.activation
        .operator_io()
        .expect("operator retried startup port is composed");
    let runtime = rig.activation.runtime();
    let channel = ended_target_channel(&rig, "a3-retry-deactivated").await?;
    let mut locker = rig.pool.get().await?;
    let locker_pid = backend_pid(&locker).await?;
    let tx = locker.transaction().await?;
    tx.query_one(HOLD_CHANNEL_ROW, &[&channel.id]).await?;

    assert!(
        !runtime.activate_or_retry(&channel).await,
        "a transient connect failure must leave the channel to its retry"
    );
    // The retry first waits out the policy's base delay; each probe gives up after WAIT.
    tokio::time::timeout(
        gobby_comms::runtime::RetryPolicy::default().base + WAIT,
        async { while wait_until_blocks(&rig, locker_pid).await.is_err() {} },
    )
    .await
    .context("the retry's reconcile waits for the held channel row")?;
    assert_published_unpolled(runtime, &channel).await?;
    tokio::time::timeout(WAIT, runtime.deactivate(&channel.name, Some(&channel)))
        .await
        .context("deactivate while the retry's reconcile is blocked")?;
    assert!(
        runtime.active_channel(&channel.name).is_none(),
        "the deactivated channel must not stay active"
    );
    tx.commit().await?;
    assert_eq!(
        released(&mut lifecycle).await?,
        (0, 1),
        "an overtaken retry must disconnect its adapter once and never poll it"
    );
    assert_eq!(
        runtime.retry_status(&channel.name)["retry_pending"],
        json!(false),
        "the deactivated channel must keep no retry"
    );
    runtime.stop().await;
    Ok(())
}

#[tokio::test]
async fn reconnect_after_approval_refuses_the_old_press() -> Result<()> {
    const INSERT_GATE: i64 = 5350;
    let loopback = TelegramLoopback::new().await?;
    let root = loopback.root.clone();
    let rig = Rig::with_operator_inputs(
        [],
        loopback.config(),
        OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&root, writer)
            })),
        },
    )
    .await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator menu reconnect port is composed");
    let runtime = rig.activation.runtime();
    let project = rig.project().await?;
    let successor = rig.session(project, "active", "codex", None).await?;
    let channel = telegram_channel("a3-menu-reconnected", project);
    rig.seed_channel(&channel).await?;
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;
    let displaced = Arc::downgrade(
        &runtime
            .active_channel(&channel.name)
            .context("first adapter active")?
            .adapter,
    );

    // The same insert gate as the replaced-channel row: the press is approved, then waits
    // at its first channel access after the check while the channel reconnects.
    fixture_schema_change(
        &rig,
        format!(
            "CREATE FUNCTION a3_hold_inbound() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM pg_advisory_xact_lock({INSERT_GATE}); RETURN NULL; END $$; \
             CREATE TRIGGER a3_hold_inbound AFTER INSERT ON comms_messages \
             FOR EACH ROW WHEN (NEW.direction = 'inbound') EXECUTE FUNCTION a3_hold_inbound()"
        ),
    )
    .await?;
    let gate = rig.pool.get().await?;
    let gate_pid = backend_pid(&gate).await?;
    gate.execute("SELECT pg_advisory_lock($1)", &[&INSERT_GATE])
        .await?;

    let payload = json!({"op": "set", "channel_id": channel.id, "session_id": successor});
    let mut locker = rig.pool.get().await?;
    let locker_pid = backend_pid(&locker).await?;
    let press = press_agent_menu(&rig, &channel, &loopback, Some("agent_target"), payload);
    tokio::pin!(press);
    let reconnect = async {
        wait_until_blocks(&rig, gate_pid).await?;
        let tx = locker.transaction().await?;
        tokio::try_join!(
            async {
                tx.batch_execute("LOCK TABLE comms_channels IN ACCESS EXCLUSIVE MODE")
                    .await?;
                Ok::<(), anyhow::Error>(())
            },
            async {
                let queued = "SELECT cardinality(pg_blocking_pids($1)) > 0";
                wait_for_lock_state(&rig, queued, locker_pid).await?;
                gate.execute("SELECT pg_advisory_unlock($1)", &[&INSERT_GATE])
                    .await?;
                Ok(())
            },
        )?;
        wait_until_blocks(&rig, locker_pid).await?;
        tokio::time::timeout(WAIT, runtime.activate(&channel))
            .await
            .context("reconnect the same channel")??;
        Ok::<_, anyhow::Error>(tx)
    };
    let tx = tokio::select! {
        tx = reconnect => tx?,
        pressed = &mut press => {
            panic!("the menu press finished before the reconnect: {pressed:?}")
        }
    };
    tx.commit().await?;
    drop(
        tokio::time::timeout(WAIT, press)
            .await
            .context("finish the displaced press")?,
    );

    assert_eq!(
        rig.config(&channel).await?,
        Value::Object(channel.config_json.clone()),
        "the reconnected channel must not receive the displaced selection"
    );
    let active = runtime
        .active_channel(&channel.name)
        .context("reconnected channel active")?;
    assert_eq!(active.config.id, channel.id);
    assert!(
        !std::ptr::addr_eq(displaced.as_ptr(), Arc::as_ptr(&active.adapter)),
        "the reconnect must publish a new adapter"
    );
    assert_eq!(
        active.config.config_json["telegram_agent_targets"],
        json!({})
    );
    drop(active);
    let listed = tools
        .call(
            "gobby-communications",
            "list_conversation_attachments",
            binding_context(&rig, project, successor),
            json!({}),
        )
        .await?;
    assert_eq!(listed["attachments"], json!([]), "{listed}");
    runtime.stop().await;
    Ok(())
}

/// A press approved at settle whose channel reconnects under the same id while its inbound
/// row is still being inserted: the commit keeps the settle-time selection, so the press is
/// refused and nothing is written, as when the reconnect follows the insert.
#[tokio::test]
async fn reconnect_during_the_insert_refuses_the_settled_press() -> Result<()> {
    const INSERT_GATE: i64 = 5402;
    let loopback = TelegramLoopback::new().await?;
    let root = loopback.root.clone();
    let rig = Rig::with_operator_inputs(
        [],
        loopback.config(),
        OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&root, writer)
            })),
        },
    )
    .await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator menu reconnect port is composed");
    let runtime = rig.activation.runtime();
    let project = rig.project().await?;
    let successor = rig.session(project, "active", "codex", None).await?;
    let channel = telegram_channel("a3-menu-reconnected-mid-insert", project);
    rig.seed_channel(&channel).await?;
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;
    let displaced = Arc::downgrade(
        &runtime
            .active_channel(&channel.name)
            .context("first adapter active")?
            .adapter,
    );

    // The press settles, then waits inside its inbound insert while the channel reconnects.
    fixture_schema_change(
        &rig,
        format!(
            "CREATE FUNCTION a3_hold_inbound() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM pg_advisory_xact_lock({INSERT_GATE}); RETURN NULL; END $$; \
             CREATE TRIGGER a3_hold_inbound AFTER INSERT ON comms_messages \
             FOR EACH ROW WHEN (NEW.direction = 'inbound') EXECUTE FUNCTION a3_hold_inbound()"
        ),
    )
    .await?;
    let gate = rig.pool.get().await?;
    let gate_pid = backend_pid(&gate).await?;
    gate.execute("SELECT pg_advisory_lock($1)", &[&INSERT_GATE])
        .await?;

    let payload = json!({"op": "set", "channel_id": channel.id, "session_id": successor});
    let press = press_agent_menu(&rig, &channel, &loopback, Some("agent_target"), payload);
    tokio::pin!(press);
    let reconnect = async {
        wait_until_blocks(&rig, gate_pid).await?;
        tokio::time::timeout(WAIT, runtime.activate(&channel))
            .await
            .context("reconnect the same channel")??;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        reconnected = reconnect => reconnected?,
        pressed = &mut press => {
            panic!("the menu press finished before the reconnect: {pressed:?}")
        }
    }
    gate.execute("SELECT pg_advisory_unlock($1)", &[&INSERT_GATE])
        .await?;
    drop(
        tokio::time::timeout(WAIT, press)
            .await
            .context("finish the displaced press")?,
    );

    assert_eq!(
        rig.config(&channel).await?,
        Value::Object(channel.config_json.clone()),
        "the reconnected channel must not receive the settled press's selection"
    );
    let active = runtime
        .active_channel(&channel.name)
        .context("reconnected channel active")?;
    assert_eq!(active.config.id, channel.id);
    assert!(
        !std::ptr::addr_eq(displaced.as_ptr(), Arc::as_ptr(&active.adapter)),
        "the reconnect must publish a new adapter"
    );
    assert_eq!(
        active.config.config_json["telegram_agent_targets"],
        json!({})
    );
    drop(active);
    let listed = tools
        .call(
            "gobby-communications",
            "list_conversation_attachments",
            binding_context(&rig, project, successor),
            json!({}),
        )
        .await?;
    assert_eq!(listed["attachments"], json!([]), "{listed}");
    runtime.stop().await;
    Ok(())
}

/// Guard: one inbound batch settles every press before it commits any, so no bound on the
/// settled presses may drop one of them. Each press switches the conversation to the other
/// target, and every durable switch is recorded in order.
#[tokio::test]
async fn one_batch_of_forty_presses_commits_every_switch() -> Result<()> {
    const PRESSES: usize = 40;
    let loopback = TelegramLoopback::new().await?;
    let root = loopback.root.clone();
    let rig = Rig::with_operator_inputs(
        [],
        loopback.config(),
        OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&root, writer)
            })),
        },
    )
    .await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator menu batch port is composed");
    let project = rig.project().await?;
    let first = rig.session(project, "active", "codex", None).await?;
    let second = rig.session(project, "active", "codex", None).await?;
    let channel = telegram_channel("a3-menu-batch-of-forty", project);
    rig.seed_channel(&channel).await?;
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    fixture_schema_change(
        &rig,
        format!(
            "CREATE TABLE a3_switches (seq bigserial PRIMARY KEY, target text); \
             CREATE FUNCTION a3_record_switch() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN INSERT INTO a3_switches (target) \
             VALUES (NEW.config_json #>> '{{telegram_agent_targets,dm:{CHAT}}}'); \
             RETURN NULL; END $$; \
             CREATE TRIGGER a3_record_switch AFTER UPDATE ON comms_channels FOR EACH ROW \
             WHEN (NEW.id = '{}'::uuid AND \
             OLD.config_json #> '{{telegram_agent_targets,dm:{CHAT}}}' IS DISTINCT FROM \
             NEW.config_json #> '{{telegram_agent_targets,dm:{CHAT}}}') \
             EXECUTE FUNCTION a3_record_switch()",
            channel.id,
        ),
    )
    .await?;

    let targets = (0..PRESSES)
        .map(|press| if press % 2 == 0 { first } else { second })
        .collect::<Vec<_>>();
    let mut updates = Vec::with_capacity(PRESSES);
    for &target in &targets {
        let payload = json!({"op": "set", "channel_id": channel.id, "session_id": target});
        updates.push(
            agent_menu_press(&rig, &channel, &loopback, Some("agent_target"), payload).await?,
        );
    }
    let selected = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("selected adapter")?;
    let headers = [(
        "x-telegram-bot-api-secret-token".to_owned(),
        WEBHOOK_SECRET.to_owned(),
    )];
    let mut batch = Vec::with_capacity(PRESSES);
    for update in &updates {
        let bytes = serde_json::to_vec(update)?;
        batch.extend(
            selected
                .adapter
                .inbound(InboundDelivery::Pushed {
                    payload: &bytes,
                    headers: &headers,
                })
                .await?,
        );
    }
    assert_eq!(batch.len(), PRESSES, "every press parses to one message");
    let handled = rig
        .activation
        .inbound()
        .handle_verified_inbound(&channel.name, channel.id, batch)
        .await
        .map_err(sink_failure)?;
    selected.adapter.acknowledge(&handled).await?;
    drop(selected);

    let switches = rig
        .pool
        .get()
        .await?
        .query("SELECT target FROM a3_switches ORDER BY seq", &[])
        .await?
        .iter()
        .map(|row| row.get::<_, Option<String>>(0))
        .collect::<Vec<_>>();
    let expected = targets
        .iter()
        .map(|target| Some(target.to_string()))
        .collect::<Vec<_>>();
    assert_eq!(
        switches, expected,
        "every press in the batch must commit its own switch, in order"
    );
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"][format!("dm:{CHAT}")],
        json!(second)
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

/// The raw holder and its managed flag are not visible from gdaemon. A holder left behind
/// would come back live when its session resumes, and would refuse another session's
/// attach, so both are asserted after the resume.
#[tokio::test]
async fn committed_reconcile_after_a_dropped_startup_leaves_no_binding() -> Result<()> {
    let [dropped, restarted] = [lifecycle_probe().0, lifecycle_probe().0];
    let rig = Rig::new([dropped, restarted], None, Map::new()).await?;
    let operator = rig
        .activation
        .operator_io()
        .expect("operator committed reconcile port is composed");
    let runtime = rig.activation.runtime();
    let channel = ended_target_channel(&rig, "a3-startup-committed").await?;
    let conversation = format!("dm:{CHAT}");
    let ended: Uuid = serde_json::from_value(
        channel.config_json["telegram_agent_targets"][&conversation].clone(),
    )?;
    let project: Uuid = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
    let mut locker = rig.pool.get().await?;
    let locker_pid = backend_pid(&locker).await?;
    let tx = locker.transaction().await?;
    tx.query_one(HOLD_CHANNEL_ROW, &[&channel.id]).await?;

    let mut start = operator.start_channel(&channel);
    block_startup(&rig, &mut start, locker_pid).await?;
    assert_published_unpolled(runtime, &channel).await?;
    drop(start);
    tx.commit().await?;
    tokio::time::timeout(WAIT, async {
        while rig.config(&channel).await?["telegram_agent_targets"] != json!({}) {
            tokio::task::yield_now().await;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("the dropped startup's reconcile commits")??;

    let stored = store::channel_by_name(&rig.pool, &channel.name)
        .await?
        .context("stored channel")?;
    tokio::time::timeout(WAIT, operator.start_channel(&stored))
        .await
        .context("start the channel again")?
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;
    let list = |session| {
        tools.call(
            "gobby-communications",
            "list_conversation_attachments",
            binding_context(&rig, project, session),
            json!({}),
        )
    };
    let listed = list(ended).await?;
    assert_eq!(listed["attachments"], json!([]), "{listed}");
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"],
        json!({})
    );

    rig.set_status(ended, "active").await?;
    let listed = list(ended).await?;
    assert_eq!(
        listed["attachments"],
        json!([]),
        "a resumed session must not get back a binding its reconcile cleared: {listed}"
    );
    let other = rig.session(project, "active", "codex", None).await?;
    bind_session(
        &tools,
        binding_context(&rig, project, other),
        &channel,
        other,
    )
    .await?;
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"],
        json!({conversation: other})
    );
    runtime.stop().await;
    Ok(())
}
