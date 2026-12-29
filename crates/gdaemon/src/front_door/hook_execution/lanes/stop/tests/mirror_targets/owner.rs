use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use gobby_comms::adapter::{
    AdapterCall, ChannelAdapter, FetchedAttachment, InboundAttachment, InboundDelivery,
    InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::inbound::files::StoredInboundAttachment;
use gobby_comms::inbound::{
    AppliedQuestion, InboundCall, InboundComms, InboundIdentity, OperatorQuestionClaim,
    OperatorQuestionFeedback, OperatorTarget, QuestionRoute,
};
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::runtime::{ActiveChannels, AdapterFactory};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_actions::{ActionSession, OperatorConversation};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::write_fence::WriteFence;
use gobby_runtime::secrets::SecretStore;

use crate::comms_activation::{CommsActions, CommsActivation, NativeCommsInputs};

use super::{
    Arc, BoxFut, Context, Fixture, HUB, Mutex, PROJECT, Pool, SESSION, USER, Uuid, Value, json,
};

pub(super) struct LiveOwner {
    pub(super) activation: CommsActivation,
    pool: Arc<Pool>,
    channel: ChannelConfig,
    tools: ToolRegistry,
}

impl LiveOwner {
    pub(super) async fn open(fixture: &Fixture) -> anyhow::Result<Self> {
        let home = &fixture.handles.home;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(home.join("comms_attachments"))?;
        let pool = Arc::clone(&fixture.handles.pool);
        // Every mirror test owns a fresh database and simulates the active daemon.
        const DEPLOYMENT: &str = "stopmirrorowner1";
        pool.get()
            .await?
            .execute(
                "INSERT INTO deployment_runtime
                    (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&DEPLOYMENT],
            )
            .await?;
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
        let config = fixture.handles.config.clone();
        let activation = CommsActivation::compose(
            true,
            home,
            config,
            NativeCommsInputs {
                pool: Arc::clone(&pool),
                machine_id: HUB,
                actions: CommsActions::Supplied(Arc::new(NoInboundDelivery)),
                adapters: Arc::new(LocalAdapterFactory),
                secrets: Arc::new(SecretStore::new(Arc::clone(&pool), home.clone())),
            },
        )
        .map_err(|error| anyhow::anyhow!("compose communications: {error}"))?
        .context("fixture has a native communications owner")?;
        let channel = ChannelConfig {
            id: Uuid::new_v4(),
            channel_type: "telegram".into(),
            name: "stop-local-telegram".into(),
            enabled: true,
            config_json: serde_json::Map::from_iter([
                ("operator_project_id".into(), json!(PROJECT)),
                ("telegram_agent_targets".into(), json!({})),
            ]),
            webhook_secret: None,
        };
        pool.get()
            .await?
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json)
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
        activation.runtime().activate(&channel).await?;
        let operator = activation.operator_io().context("native operator")?;
        let tools = ToolRegistry::new(vec![Box::new(OwnerTools(Mutex::new(Some(
            operator.attachment_tools().server(),
        ))))])?;
        Ok(Self {
            activation,
            pool,
            channel,
            tools,
        })
    }

    pub(super) async fn attach(&self, conversation: &str, session: Uuid) -> anyhow::Result<()> {
        let reply = self
            .tools
            .call(
                "gobby-communications",
                "attach_conversation",
                tool_context(session),
                json!({"channel": self.channel.name, "conversation_id": conversation}),
            )
            .await?;
        assert_eq!(reply["session_id"], json!(session), "{reply}");
        if conversation.starts_with("group:") {
            let row = self
                .pool
                .get()
                .await?
                .query_one(
                    "SELECT config_json -> 'telegram_agent_targets' AS targets
                 FROM comms_channels WHERE id = $1",
                    &[&self.channel.id],
                )
                .await?;
            let targets: Option<Value> = row.get("targets");
            assert_eq!(targets, Some(json!({})), "the group target is memory-only");
        }
        Ok(())
    }

    pub(super) async fn assert_negative_reads(&self) -> anyhow::Result<()> {
        let reader = self.activation.mirror_read();
        let id = SESSION.to_string();
        assert!(!reader.has_transcript_mirror_attachment("invalid").await?);
        let other = Uuid::new_v4();
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, project_id, source, status)
             VALUES ($1, $2, $3, $4, 'claude', 'idle')",
                &[&other, &other.to_string(), &HUB, &PROJECT],
            )
            .await?;
        drop(client);
        self.attach("group:4104", other).await?;
        assert!(!reader.has_transcript_mirror_attachment(&id).await?);
        self.attach("group:4105", SESSION).await?;
        assert!(reader.has_transcript_mirror_attachment(&id).await?);
        let client = self.pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET status = 'completed' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        assert!(!reader.has_transcript_mirror_attachment(&id).await?);
        client
            .execute(
                "UPDATE sessions SET status = 'idle' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        client
            .execute(
                "UPDATE comms_channels SET enabled = FALSE WHERE id = $1",
                &[&self.channel.id],
            )
            .await?;
        drop(client);
        let runtime = self.activation.runtime();
        let mut disabled = self.channel.clone();
        disabled.enabled = false;
        runtime.activate(&disabled).await?;
        let published = runtime
            .active_channel(&disabled.name)
            .context("disabled Telegram snapshot is still published")?;
        assert_eq!(published.config.id, self.channel.id);
        assert_eq!(published.config.channel_type, "telegram");
        assert!(!published.config.enabled);
        let attachments = self
            .tools
            .call(
                "gobby-communications",
                "list_conversation_attachments",
                tool_context(SESSION),
                json!({}),
            )
            .await?;
        assert!(
            attachments["attachments"]
                .as_array()
                .context("list of live attachments")?
                .contains(&json!({
                    "channel": self.channel.name,
                    "conversation_id": "group:4105",
                    "session_id": SESSION,
                })),
            "the disabled snapshot still has the live group attachment"
        );
        assert!(!reader.has_transcript_mirror_attachment(&id).await?);
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE comms_channels SET enabled = TRUE, channel_type = 'slack' WHERE id = $1",
                &[&self.channel.id],
            )
            .await?;
        let mut non_telegram = self.channel.clone();
        non_telegram.channel_type = "slack".into();
        runtime.activate(&non_telegram).await?;
        assert!(!reader.has_transcript_mirror_attachment(&id).await?);
        runtime.stop().await;
        Ok(())
    }
}

fn tool_context(session: Uuid) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_string()),
        project_id: Some(PROJECT.to_string()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_string(),
            user_id: Some(USER.to_string()),
            project_id: PROJECT.to_string(),
        }),
        ..ToolContext::default()
    }
}

struct OwnerTools(Mutex<Option<ToolServer>>);

impl ToolFamily for OwnerTools {
    fn server(&self) -> ToolServer {
        self.0
            .lock()
            .expect("tool server lock")
            .take()
            .expect("one registration")
    }
}

struct LocalAdapterFactory;

impl AdapterFactory for LocalAdapterFactory {
    fn adapter(&self, _: &str) -> Option<Arc<dyn ChannelAdapter>> {
        Some(Arc::new(LocalAdapter))
    }
}

struct LocalAdapter;

impl ChannelAdapter for LocalAdapter {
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
        panic!("fixture has no platform ingress")
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        panic!("fixture has no platform ingress")
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        panic!("fixture has no platform delivery")
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("fixture has no platform delivery")
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("fixture has no platform ingress")
    }
}

struct NoInboundDelivery;

impl InboundComms for NoInboundDelivery {
    fn channel<'a>(&'a self, _name: &'a str) -> InboundCall<'a, Option<ChannelConfig>> {
        panic!("fixture has no inbound delivery")
    }

    fn bind_first_sender<'a>(&'a self, _channel: Uuid, _sender: &'a str) -> InboundCall<'a, ()> {
        panic!("fixture has no inbound delivery")
    }

    fn message_by_key<'a>(
        &'a self,
        _channel: Uuid,
        _destination: &'a str,
        _platform_message_id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        panic!("fixture has no inbound delivery")
    }

    fn outbound_reply<'a>(
        &'a self,
        _channel_name: &'a str,
        _destination: &'a str,
        _platform_message_id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        panic!("fixture has no inbound delivery")
    }

    fn identity<'a>(
        &'a self,
        _channel: Uuid,
        _sender: &'a str,
    ) -> InboundCall<'a, Option<InboundIdentity>> {
        panic!("fixture has no inbound delivery")
    }

    fn upsert_identity(
        &self,
        _identity: InboundIdentity,
        _link_session: bool,
    ) -> InboundCall<'_, Uuid> {
        panic!("fixture has no inbound delivery")
    }

    fn session(&self, _id: Uuid) -> InboundCall<'_, Option<ActionSession>> {
        panic!("fixture has no inbound delivery")
    }

    fn register_session<'a>(&'a self, _external_id: &'a str) -> InboundCall<'a, Uuid> {
        panic!("fixture has no inbound delivery")
    }

    fn attached_session<'a>(
        &'a self,
        _channel: Uuid,
        _conversation: &'a str,
    ) -> InboundCall<'a, Option<Uuid>> {
        panic!("fixture has no inbound delivery")
    }

    fn track_thread<'a>(
        &'a self,
        _channel: Uuid,
        _session: Uuid,
        _thread: &'a str,
    ) -> InboundCall<'a, ()> {
        panic!("fixture has no inbound delivery")
    }

    fn insert<'a>(
        &'a self,
        _message: &'a CommsMessage,
        _attachments: &'a [StoredInboundAttachment],
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        panic!("fixture has no inbound delivery")
    }

    fn settle_callback<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _message: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool> {
        panic!("fixture has no inbound delivery")
    }

    fn accept_callback<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _message: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>> {
        panic!("fixture has no inbound delivery")
    }

    fn handle_session_action<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        panic!("fixture has no inbound delivery")
    }

    fn emit_message_received<'a>(&'a self, _message: &'a CommsMessage) -> InboundCall<'a, ()> {
        panic!("fixture has no inbound delivery")
    }

    fn operator_conversation<'a>(
        &'a self,
        _channel_name: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn reconcile_operator_target<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _conversation_id: &'a str,
    ) -> InboundCall<'a, OperatorTarget> {
        Box::pin(async { Ok(OperatorTarget::Nobody) })
    }

    fn claim_offline_notice<'a>(&'a self, _: Uuid, _: &'a str, _: Uuid) -> InboundCall<'a, bool> {
        unreachable!("no offline operator target")
    }

    fn recover_operator_messages(&self, _channel_id: Uuid) -> InboundCall<'_, Vec<CommsMessage>> {
        panic!("fixture has no inbound delivery")
    }

    fn get_message(&self, _message_id: Uuid) -> InboundCall<'_, Option<CommsMessage>> {
        panic!("fixture has no inbound delivery")
    }

    fn handle_operator_action<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        panic!("fixture has no inbound delivery")
    }

    fn classify_operator_question<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _message: &'a CommsMessage,
    ) -> InboundCall<'a, QuestionRoute> {
        panic!("fixture has no inbound delivery")
    }

    fn claim_operator_question<'a>(
        &'a self,
        _claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool> {
        panic!("fixture has no inbound delivery")
    }

    fn apply_operator_question<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _message: &'a CommsMessage,
        _claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion> {
        panic!("fixture has no inbound delivery")
    }

    fn complete_operator_message(
        &self,
        _message_id: Uuid,
        _session_id: Uuid,
    ) -> InboundCall<'_, ()> {
        panic!("fixture has no inbound delivery")
    }

    fn operator_question_feedback<'a>(
        &'a self,
        _: &'a ChannelConfig,
        _: &'a str,
        _: Option<&'a str>,
        _: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()> {
        panic!("fixture has no inbound delivery")
    }
}
