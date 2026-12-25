use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use anyhow::{Context, Result};
use gobby_comms::adapter::{ChannelAdapter, InboundDelivery, InboundMessage, OutboundMessage};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::InboundSink;
use gobby_comms::store::get_message;
use gobby_comms::telegram_adapter::TelegramAdapter;
use gobby_comms::telegram_decisions::DecisionLocks;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use super::WAIT;
use super::fixtures::{
    Adapter, CALLBACK_CHAT, CALLBACK_MESSAGE, ConfigWriter, REVIEW_WEBHOOK_REFERENCE,
    REVIEW_WEBHOOK_VALUE, Rig, channel,
};

#[derive(Clone, Default)]
pub(super) struct HttpLedger(
    pub(super) Arc<Mutex<Vec<(axum::http::Method, String, Value)>>>,
    pub(super) Arc<Mutex<VecDeque<Value>>>,
);

pub(super) async fn telegram_loopback(
    axum::extract::State(ledger): axum::extract::State<HttpLedger>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let operation = uri.path().rsplit('/').next().unwrap_or_default();
    ledger.0.lock().unwrap().push((
        method,
        operation.into(),
        serde_json::from_slice(&body).unwrap_or(Value::Null),
    ));
    let result = match operation {
        "getMe" => json!({"id": 42, "username": "fixture_bot"}),
        "getUpdates" => serde_json::to_value(
            ledger
                .1
                .lock()
                .unwrap()
                .pop_front()
                .into_iter()
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        "sendMessage" => json!({"message_id": 4215}),
        _ => json!(true),
    };
    if operation == "sendMessage"
        && body
            .windows(b"fixture-redirect".len())
            .any(|part| part == b"fixture-redirect")
    {
        return (
            axum::http::StatusCode::TEMPORARY_REDIRECT,
            [(axum::http::header::LOCATION, "/unexpected-redirect")],
        )
            .into_response();
    }
    axum::Json(json!({"ok": true, "result": result})).into_response()
}

struct NativeTelegram {
    rig: Rig,
    channel: ChannelConfig,
    adapter: Arc<dyn ChannelAdapter>,
    ledger: HttpLedger,
    server: JoinHandle<std::io::Result<()>>,
}

impl NativeTelegram {
    async fn new(locks: Option<Arc<DecisionLocks>>) -> Result<Self> {
        let ledger = HttpLedger::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let root = format!("http://{}", listener.local_addr()?);
        let router = axum::Router::new()
            .fallback(telegram_loopback)
            .with_state(ledger.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let adapter: Arc<dyn ChannelAdapter> = Arc::new(TelegramAdapter::with_api_root(
            &root,
            Arc::new(ConfigWriter),
        ));
        let rig = match locks {
            Some(locks) => Rig::with_decision_locks([adapter.clone()], locks)?,
            None => Rig::new([adapter.clone()])?,
        };
        let mut channel = channel("a2-review-regressions", "telegram");
        channel
            .config_json
            .insert("bot_token".into(), json!("4215:callback-loopback"));
        channel.webhook_secret = Some(REVIEW_WEBHOOK_REFERENCE.into());
        rig.seed_channel(&channel).await?;
        timeout(WAIT, rig.activation.runtime().activate(&channel)).await??;
        Ok(Self {
            rig,
            channel,
            adapter,
            ledger,
            server,
        })
    }

    async fn receive(&self, webhook: bool, update: Value) -> Result<Vec<InboundMessage>> {
        let messages = if webhook {
            let payload = serde_json::to_vec(&update)?;
            let headers = [(
                "x-telegram-bot-api-secret-token".into(),
                REVIEW_WEBHOOK_VALUE.into(),
            )];
            timeout(
                WAIT,
                self.adapter.inbound(InboundDelivery::Pushed {
                    payload: &payload,
                    headers: &headers,
                }),
            )
            .await??
        } else {
            self.ledger.1.lock().unwrap().push_back(update);
            timeout(WAIT, self.adapter.inbound(InboundDelivery::Poll)).await??
        };
        Ok(messages)
    }

    fn calls(&self, operation: &str) -> usize {
        self.ledger
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, name, _)| name == operation)
            .count()
    }
}

impl Drop for NativeTelegram {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn native_callback_without_policy_refuses_poll_and_verified_webhook() -> Result<()> {
    let fixture = NativeTelegram::new(None).await?;
    let session = Uuid::new_v4();
    let chat = CALLBACK_CHAT.to_string();
    fixture.rig.seed_session(session, 34, "active").await?;
    let source = fixture
        .rig
        .seed_outbound(fixture.channel.id, &CALLBACK_MESSAGE.to_string(), &chat)
        .await?;
    for (webhook, offset) in [(false, 10), (true, 20)] {
        let text = fixture
            .receive(
                webhook,
                json!({"update_id": offset, "message": {
                    "message_id": offset, "chat": {"id": 4212, "type": "private"},
                    "from": {"id": 4212}, "text": "authenticated fixture text",
                }}),
            )
            .await?;
        assert_eq!(
            text.len(),
            1,
            "the ordinary update traverses the same live transport"
        );
        assert_eq!(text[0].content, "authenticated fixture text");
        let sent = fixture
            .adapter
            .outbound(&OutboundMessage {
                platform_destination: chat.clone(),
                platform_thread_id: Some("17".into()),
                content: "fixture question".into(),
                content_type: "text".into(),
                id: Some(source.to_string()),
                session_id: Some(session.to_string()),
                metadata: json!({
                    "inline_keyboard": [[{"text": "Fixture", "value": "selection"}]],
                    "callback_action": "ask_user_question", "callback_ttl_seconds": 100,
                })
                .as_object()
                .unwrap()
                .clone(),
            })
            .await?;
        assert_eq!(sent.as_deref(), Some(CALLBACK_MESSAGE.to_string().as_str()));
        let token = fixture
            .ledger
            .0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(_, name, _)| name == "sendMessage")
            .and_then(|(_, _, body)| {
                body["reply_markup"]["inline_keyboard"][0][0]["callback_data"].as_str()
            })
            .context("loopback recorded the bound keyboard token")?
            .to_owned();
        let messages = fixture.receive(webhook, json!({
            "update_id": offset + 1, "callback_query": {
                "id": format!("fixture-no-policy-{offset}"), "data": token, "from": {"id": 4212},
                "message": {"message_id": CALLBACK_MESSAGE, "message_thread_id": 17,
                    "chat": {"id": CALLBACK_CHAT, "type": "supergroup"}},
            },
        })).await?;
        assert!(
            messages.is_empty(),
            "native ingress without callback policy must refuse a bound press (webhook={webhook})"
        );
        fixture
            .rig
            .activation
            .inbound()
            .handle_verified_inbound(&fixture.channel.name, fixture.channel.id, messages.clone())
            .await
            .map_err(|error| anyhow::anyhow!("callback fixture delivery: {error}"))?;
        fixture.adapter.acknowledge(&messages).await?;
        assert!(fixture.rig.actions.settlements.lock().unwrap().is_empty());
        assert_eq!(fixture.calls("answerCallbackQuery"), 0);
    }
    fixture.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn keyboard_edits_wait_for_the_owner_settlement_lock() -> Result<()> {
    let locks = Arc::new(DecisionLocks::new());
    let fixture = NativeTelegram::new(Some(Arc::clone(&locks))).await?;
    let chat = CALLBACK_CHAT.to_string();
    let source = fixture
        .rig
        .seed_outbound(fixture.channel.id, &CALLBACK_MESSAGE.to_string(), &chat)
        .await?;
    let before = get_message(&fixture.rig.pool, source)
        .await?
        .context("original keyboard row")?;
    let lock = locks.for_decision(source);
    let owner_lock = Arc::downgrade(&lock);
    let (held_tx, held_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let settlement = tokio::spawn(async move {
        let _guard = lock.lock().await;
        let _ = held_tx.send(());
        let _ = release_rx.await;
    });
    timeout(WAIT, held_rx).await??;
    let references_before_edit = owner_lock.strong_count();

    let questions = fixture
        .rig
        .activation
        .question_comms()
        .context("composed keyboard edit must use the owner decision lock")?;
    let mut edit = questions.edit_keyboard_message(
        &fixture.channel.name,
        source,
        "updated question",
        &chat,
        None,
    );
    assert!(
        poll_fn(|cx| Poll::Ready(edit.as_mut().poll(cx).is_pending())).await,
        "edit reaches the already-held decision lock"
    );
    assert_eq!(
        owner_lock.strong_count(),
        references_before_edit + 1,
        "pending edit retains the exact decision lock held by settlement"
    );
    assert_eq!(get_message(&fixture.rig.pool, source).await?, Some(before));
    assert_eq!(fixture.calls("editMessageText"), 0);

    release_tx.send(()).expect("owner lock held until release");
    timeout(WAIT, settlement).await??;
    timeout(WAIT, edit).await??;
    let after = get_message(&fixture.rig.pool, source)
        .await?
        .context("edited keyboard row")?;
    assert_eq!(after.metadata_json["callback_generation"], 1);
    assert_eq!(fixture.calls("editMessageText"), 1);
    fixture.rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn named_seat_sender_label_uses_definition_display_name() -> Result<()> {
    let adapter: Arc<dyn ChannelAdapter> = Arc::new(Adapter::default());
    let rig = Rig::new([adapter])?;
    let channel = channel("a2-named-seat-label", "telegram");
    let session = Uuid::new_v4();
    rig.seed_channel(&channel).await?;
    rig.seed_session_in_project(session, 35, "active", Some("label-named-seat"))
        .await?;
    let connection = rig.pool.get().await?;
    connection
        .execute(
            "UPDATE sessions SET source = 'codex' WHERE id = $1",
            &[&session],
        )
        .await?;
    let seat = format!("  fieldnote-\t_fieldnote_{}  ", "fieldnote--".repeat(8));
    connection
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&session, &json!({"_agent_type": seat})],
        )
        .await?;
    drop(connection);
    rig.activation.runtime().activate(&channel).await?;
    let publisher = rig
        .activation
        .decision_publisher()
        .context("named seat must resolve its configured display label")?;
    let expected = format!("{} (label-named-seat#35)", "Fieldnote ".repeat(8));
    assert_eq!(
        publisher
            .sender_label(&channel, Some(session))
            .await?
            .as_deref(),
        Some(expected.as_str())
    );
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE session_variables SET variables = $2 WHERE session_id = $1",
            &[&session, &json!({"_agent_type": "default"})],
        )
        .await?;
    assert_eq!(
        publisher
            .sender_label(&channel, Some(session))
            .await?
            .as_deref(),
        Some("Codex (label-named-seat#35)")
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn padded_default_sender_label_uses_definition_display_name() -> Result<()> {
    let adapter: Arc<dyn ChannelAdapter> = Arc::new(Adapter::default());
    let rig = Rig::new([adapter])?;
    let channel = channel("a2-padded-default-label", "telegram");
    let session = Uuid::new_v4();
    rig.seed_channel(&channel).await?;
    rig.seed_session_in_project(session, 36, "active", Some("label-padded-default"))
        .await?;
    let connection = rig.pool.get().await?;
    connection
        .execute(
            "UPDATE sessions SET source = 'codex' WHERE id = $1",
            &[&session],
        )
        .await?;
    connection
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&session, &json!({"_agent_type": " default "})],
        )
        .await?;
    drop(connection);
    rig.activation.runtime().activate(&channel).await?;
    let publisher = rig
        .activation
        .decision_publisher()
        .expect("padded default seat must resolve its definition display label");
    assert_eq!(
        publisher
            .sender_label(&channel, Some(session))
            .await?
            .as_deref(),
        Some("Default (label-padded-default#36)")
    );
    rig.activation.runtime().stop().await;
    Ok(())
}
