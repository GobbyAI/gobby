use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, PlatformIdentity,
    SecretLookup,
};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::responder::BUSY_RESPONSE;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::store::{self, MessageQuery};
use gobby_comms::telegram_decisions::{EditError, StoredEdit};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::approvals::chatting_with_adapters;
use super::super::sink_failure;
use super::{Host, Native, drained};

#[derive(Default)]
struct ReplyAdapter {
    sent: Mutex<Vec<OutboundMessage>>,
    side_effects: AtomicUsize,
    route_required: bool,
}

impl ReplyAdapter {
    fn take(&self) -> Vec<OutboundMessage> {
        std::mem::take(&mut *self.sent.lock().unwrap())
    }
}

impl ChannelAdapter for ReplyAdapter {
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
        panic!("the fixture delivers normalized messages directly to the sink")
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async move {
            if self.route_required
                && message
                    .metadata
                    .get("teams_reply_service_url")
                    .and_then(Value::as_str)
                    .is_none()
            {
                return Err(AdapterError::Config("missing fixture route".into()));
            }
            self.sent.lock().unwrap().push(message.clone());
            Ok(Some(Uuid::new_v4().to_string()))
        })
    }

    fn send_typing<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> AdapterCall<'a, ()> {
        self.side_effects.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }

    fn set_reaction<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<&'a str>,
    ) -> AdapterCall<'a, ()> {
        self.side_effects.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }

    fn edit_stored<'a>(&'a self, _: StoredEdit<'a>) -> BoxFut<'a, Result<(), EditError>> {
        self.side_effects.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("the fixture sends text only")
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("the fixture receives text only")
    }
}

#[derive(Clone, Copy)]
struct ChannelRow {
    kind: &'static str,
    sender: &'static str,
    destination: &'static str,
    thread: Option<&'static str>,
    service_url: Option<&'static str>,
}

const EMAIL_COMMAND_MESSAGE_ID: &str = "<first-command@example.test>";

const CHANNELS: [ChannelRow; 5] = [
    ChannelRow {
        kind: "slack",
        sender: "U12345",
        destination: "D12345",
        thread: Some("123.456"),
        service_url: None,
    },
    ChannelRow {
        kind: "discord",
        sender: "100",
        destination: "200",
        thread: None,
        service_url: None,
    },
    ChannelRow {
        kind: "teams",
        sender: "teams-sender",
        destination: "teams-chat",
        thread: Some("activity-1"),
        service_url: Some("https://smba.trafficmanager.net/amer/"),
    },
    ChannelRow {
        kind: "email",
        sender: "sender@example.test",
        destination: "sender@example.test",
        thread: Some("<root@example.test>"),
        service_url: None,
    },
    ChannelRow {
        kind: "sms",
        sender: "+15550101234",
        destination: "+15550101234",
        thread: None,
        service_url: None,
    },
];

impl ChannelRow {
    fn config(&self) -> ChannelConfig {
        let mut channel = super::super::channel(self.kind);
        channel.channel_type = self.kind.into();
        channel.config_json.extend([
            ("allow_from".into(), json!([self.sender])),
            (
                "responder".into(),
                json!({"enabled": true, "agent": "helper", "ack_reaction": "👀"}),
            ),
        ]);
        channel
    }

    async fn deliver(
        &self,
        native: &Native,
        channel: &ChannelConfig,
        sender: &str,
        text: &str,
    ) -> Result<()> {
        let mut metadata = Map::new();
        if let Some(service_url) = self.service_url {
            metadata.insert("service_url".into(), json!(service_url));
            metadata.insert(
                "conversation_reference".into(),
                json!({"service_url": service_url, "conversation_id": self.destination}),
            );
        }
        let message_id = if self.kind == "email" && self.thread.is_none() {
            EMAIL_COMMAND_MESSAGE_ID.to_owned()
        } else {
            Uuid::new_v4().to_string()
        };
        let message = InboundMessage {
            content: text.into(),
            content_type: "text".into(),
            platform_message_id: Some(message_id),
            platform_thread_id: self.thread.map(str::to_owned),
            platform_destination: self.destination.into(),
            sender: Some(PlatformIdentity {
                platform_user_id: sender.into(),
                display_name: None,
            }),
            attachments: Vec::new(),
            metadata,
        };
        native
            .rig
            .activation
            .sink()
            .handle_verified_inbound(&channel.name, channel.id, vec![message])
            .await
            .map_err(sink_failure)?;
        Ok(())
    }
}

async fn fixture(
    adapters: impl IntoIterator<Item = Arc<dyn ChannelAdapter>>,
) -> Result<(Native, Arc<Host>)> {
    let host = Arc::new(Host::default());
    let runtime =
        Arc::new(ChatRuntime::with_config_host(host.clone()).with_turn_host(host.clone()));
    let native = chatting_with_adapters(runtime, adapters).await?;
    host.pool
        .set(native.rig.pool.clone())
        .ok()
        .context("set the fake chat host pool")?;
    native.lease(1).await?;
    Ok((native, host))
}

async fn outbound(native: &Native, channel: &ChannelConfig) -> Result<Vec<CommsMessage>> {
    Ok(store::list_messages(
        &native.rig.pool,
        &MessageQuery {
            channel_id: Some(channel.id),
            session_id: None,
            direction: Some(Direction::Outbound),
            limit: 100,
            offset: 0,
        },
    )
    .await?)
}

async fn allow_only(native: &Native, channel: &ChannelConfig, senders: &[&str]) -> Result<()> {
    let runtime = native.rig.activation.runtime();
    let active = runtime
        .active_channel(&channel.name)
        .context("active fixture channel")?;
    let patch = Map::from_iter([("allow_from".into(), json!(senders))]);
    assert!(runtime.apply_active_config_patch(&active, &patch));
    Ok(())
}

#[tokio::test]
async fn native_chat_channels_admit_reply_command_and_queue_per_channel() -> Result<()> {
    let adapter = Arc::new(ReplyAdapter::default());
    let adapters = CHANNELS
        .iter()
        .map(|_| adapter.clone() as Arc<dyn ChannelAdapter>);
    let (native, host) = fixture(adapters).await?;

    for row in &CHANNELS {
        let channel = row.config();
        native.rig.seed_channel(&channel).await?;
        native.start(&channel).await?;
        let initial_turns = host.ran().len();

        row.deliver(&native, &channel, "unlisted", "ignore me")
            .await?;
        allow_only(&native, &channel, &[]).await?;
        row.deliver(&native, &channel, row.sender, "empty list")
            .await?;
        drained(&native).await?;
        assert_eq!(host.ran().len(), initial_turns, "{}", row.kind);
        assert!(adapter.take().is_empty(), "{}", row.kind);
        allow_only(&native, &channel, &[row.sender]).await?;

        row.deliver(&native, &channel, row.sender, "hello").await?;
        drained(&native).await?;
        let replies = adapter.take();
        assert_eq!(host.ran().len(), initial_turns + 1, "{}", row.kind);
        assert_eq!(replies.len(), 1, "{}: {replies:?}", row.kind);
        assert_eq!(replies[0].content, "answer: hello");
        assert_eq!(replies[0].platform_destination, row.destination);
        assert_eq!(replies[0].platform_thread_id.as_deref(), row.thread);
        if let Some(service_url) = row.service_url {
            assert_eq!(replies[0].metadata["teams_reply_service_url"], service_url);
        }
        let stored = outbound(&native, &channel).await?;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].status, "sent");

        for (command, answer) in [
            ("/new", "Started a new conversation."),
            ("/reset", "Conversation reset."),
            ("/stop", "No active turn."),
            ("/status", "Responder idle."),
            ("/help", "Commands:"),
        ] {
            let first_email = row.kind == "email" && command == "/status";
            let command_row = ChannelRow {
                thread: if first_email { None } else { row.thread },
                ..*row
            };
            command_row
                .deliver(&native, &channel, row.sender, command)
                .await?;
            let replies = adapter.take();
            assert_eq!(replies.len(), 1, "{} {command}", row.kind);
            assert!(
                replies[0].content.starts_with(answer),
                "{} {command}: {replies:?}",
                row.kind
            );
            assert_eq!(replies[0].platform_destination, row.destination);
            let expected_thread = if first_email {
                Some(EMAIL_COMMAND_MESSAGE_ID)
            } else {
                row.thread
            };
            assert_eq!(replies[0].platform_thread_id.as_deref(), expected_thread);
            if let Some(service_url) = row.service_url {
                assert_eq!(replies[0].metadata["teams_reply_service_url"], service_url);
            }
        }
        assert_eq!(host.ran().len(), initial_turns + 1, "{} commands", row.kind);

        row.deliver(&native, &channel, row.sender, "wait to stop")
            .await?;
        host.started().await?;
        row.deliver(&native, &channel, row.sender, "/stop").await?;
        drained(&native).await?;
        let replies = adapter.take();
        assert_eq!(replies.len(), 1, "{} stop", row.kind);
        assert_eq!(replies[0].content, "Stopped the active turn.");

        row.deliver(&native, &channel, row.sender, "wait for permission change")
            .await?;
        host.started().await?;
        for count in 1..=8 {
            row.deliver(&native, &channel, row.sender, &format!("queued {count}"))
                .await?;
        }
        let replies = adapter.take();
        assert_eq!(replies.len(), 1, "{} busy", row.kind);
        assert_eq!(replies[0].content, BUSY_RESPONSE);
        allow_only(&native, &channel, &[]).await?;
        host.finish.notify_one();
        drained(&native).await?;
        let replies = adapter.take();
        assert_eq!(replies.len(), 1, "{} running turn only", row.kind);
        assert!(replies[0].content.ends_with("wait for permission change"));
        assert_eq!(
            host.ran().len(),
            initial_turns + 3,
            "{} queued turns refused",
            row.kind
        );
    }
    assert_eq!(adapter.side_effects.load(Ordering::Relaxed), 0);
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_turn_cannot_reply_after_lease_loss_or_channel_identity_change() -> Result<()> {
    let row = &CHANNELS[4];
    let adapter = Arc::new(ReplyAdapter::default());
    let replacement = Arc::new(ReplyAdapter::default());
    let adapters = [
        adapter.clone() as Arc<dyn ChannelAdapter>,
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        replacement.clone(),
    ];
    let (native, host) = fixture(adapters).await?;
    for (case, regain) in [("lost", false), ("regained", true)] {
        let mut channel = row.config();
        channel.name = case.into();
        native.rig.seed_channel(&channel).await?;
        native.start(&channel).await?;
        row.deliver(&native, &channel, row.sender, "wait to lose the lease")
            .await?;
        host.started().await?;
        native.rig.pool.revoke_fence();
        if regain {
            native.lease(3).await?;
        }
        host.finish.notify_one();
        drained(&native).await?;
        assert!(adapter.take().is_empty(), "{case}");
        assert!(outbound(&native, &channel).await?.is_empty(), "{case}");
        if !regain {
            native.lease(2).await?;
        }
    }

    for case in ["disabled", "renamed", "replaced"] {
        let mut channel = row.config();
        channel.name = case.into();
        native.rig.seed_channel(&channel).await?;
        native.start(&channel).await?;
        row.deliver(&native, &channel, row.sender, "wait for channel change")
            .await?;
        host.started().await?;

        let runtime = native.rig.activation.runtime();
        runtime.deactivate(&channel.name, Some(&channel)).await;
        let new_name = format!("former-{case}");
        let client = native.rig.pool.get().await?;
        if case == "disabled" {
            client
                .execute(
                    "UPDATE comms_channels SET enabled = false WHERE id = $1",
                    &[&channel.id],
                )
                .await?;
        } else {
            client
                .execute(
                    "UPDATE comms_channels SET name = $1 WHERE id = $2",
                    &[&new_name, &channel.id],
                )
                .await?;
        }
        drop(client);
        let mut another = None;
        if case == "replaced" {
            let mut config = row.config();
            config.name.clone_from(&channel.name);
            native.rig.seed_channel(&config).await?;
            native.start(&config).await?;
            another = Some(config);
        }
        host.finish.notify_one();
        drained(&native).await?;
        if let Some(config) = another {
            assert!(outbound(&native, &config).await?.is_empty(), "{case}");
        }
        assert!(replacement.take().is_empty(), "{case}");
        assert!(adapter.take().is_empty(), "{case}");
        assert!(outbound(&native, &channel).await?.is_empty(), "{case}");
    }
    native.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_teams_turn_with_no_originating_route_records_a_failed_reply() -> Result<()> {
    let row = ChannelRow {
        service_url: None,
        ..CHANNELS[2]
    };
    let adapter = Arc::new(ReplyAdapter {
        route_required: true,
        ..ReplyAdapter::default()
    });
    let (native, host) = fixture([adapter.clone() as Arc<dyn ChannelAdapter>]).await?;
    let channel = row.config();
    native.rig.seed_channel(&channel).await?;
    native.start(&channel).await?;
    row.deliver(&native, &channel, row.sender, "missing route")
        .await?;
    drained(&native).await?;

    assert_eq!(host.ran().len(), 1);
    assert!(adapter.take().is_empty());
    let rows = outbound(&native, &channel).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "failed");
    assert_eq!(
        rows[0].metadata_json.get("teams_reply_service_url"),
        Some(&Value::Null)
    );
    assert_eq!(
        rows[0].metadata_json["platform_destination"],
        row.destination
    );
    assert!(
        rows[0]
            .error
            .as_deref()
            .is_some_and(|error| !error.is_empty())
    );
    native.rig.activation.runtime().stop().await;
    Ok(())
}
