//! A8 rows for the operator's own sends: menu refusals and the session-ended notice leave rows.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gobby_comms::adapter::InboundDelivery;
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::InboundSink;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::telegram_adapter::TelegramAdapter;
use gobby_daemon::comms_activation::OperatorIoInputs;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Rig, TelegramLoopback, TraceBuffer, WEBHOOK_SECRET, agent_menu_press, fixture_schema_change,
    sink_failure, telegram_channel,
};

const REFUSED: &str = "This agent is no longer running.";
const UNDELIVERED: &str = "The action could not be delivered.";

async fn rig(loopback: &TelegramLoopback) -> Result<Rig> {
    let root = loopback.root.clone();
    Rig::with_operator_inputs(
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
    .await
}

async fn start(rig: &Rig, channel: &ChannelConfig) -> Result<()> {
    rig.seed_channel(channel).await?;
    rig.activation
        .operator_io()
        .context("operator owner")?
        .start_channel(channel)
        .await
        .map_err(sink_failure)
}

/// The channel's outbound rows with this text.
async fn outbound_rows(rig: &Rig, channel: &ChannelConfig, content: &str) -> Result<Vec<Value>> {
    let rows = rig
        .pool
        .get()
        .await?
        .query(
            "SELECT to_jsonb(m) FROM comms_messages m \
             WHERE channel_id = $1 AND direction = 'outbound' AND content = $2",
            &[&channel.id, &content],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Delivers a press and an ordinary message as one batch.
async fn deliver_batch(rig: &Rig, channel: &ChannelConfig, press: &Value, text: i64) -> Result<()> {
    let selected = rig
        .activation
        .runtime()
        .active_channel(&channel.name)
        .context("selected adapter")?;
    let after = json!({
        "update_id": text,
        "message": {"message_id": text, "chat": {"id": 4200, "type": "private"},
            "from": {"id": 4200}, "text": "fixture text after the press"},
    });
    let headers = [(
        "x-telegram-bot-api-secret-token".to_owned(),
        WEBHOOK_SECRET.to_owned(),
    )];
    let mut messages = Vec::new();
    for update in [press, &after] {
        let payload = serde_json::to_vec(update)?;
        let delivery = InboundDelivery::Pushed {
            payload: &payload,
            headers: &headers,
        };
        messages.extend(selected.adapter.inbound(delivery).await?);
    }
    rig.activation
        .inbound()
        .handle_verified_inbound(&channel.name, channel.id, messages)
        .await
        .map_err(sink_failure)?;
    Ok(())
}

/// Row 12, menu refusals. As in Python's `_consume_safely`, a refusal that fails is logged, the
/// sender is told once if that can be recorded, and the press stays consumed.
#[tokio::test]
async fn a_menu_refusal_leaves_a_row_and_never_fails_the_batch_by_itself() -> Result<()> {
    let mut wrong = Vec::new();
    for (index, case) in ["sent", "not sent", "not recorded", "store error"]
        .into_iter()
        .enumerate()
    {
        let loopback = TelegramLoopback::new().await?;
        let rig = rig(&loopback).await?;
        let project = rig.project().await?;
        let ended = rig.session(project, "ended", "codex", None).await?;
        let channel = telegram_channel(&format!("a8-menu-{index}"), project);
        start(&rig, &channel).await?;
        let stored = rig.config(&channel).await?;
        let payload = json!({"op": "set", "channel_id": channel.id, "session_id": ended});
        let action = Some("agent_target");
        let press = agent_menu_press(&rig, &channel, &loopback, action, payload).await?;
        match case {
            "not sent" => loopback.requests.lock().unwrap().refuse_sends = true,
            "not recorded" => {
                fixture_schema_change(
                    &rig,
                    "ALTER TABLE comms_messages ADD CONSTRAINT a8_refuse_outbound \
                     CHECK (direction <> 'outbound') NOT VALID"
                        .to_owned(),
                )
                .await?;
            }
            "store error" => {
                fixture_schema_change(
                    &rig,
                    "ALTER TABLE sessions RENAME COLUMN agent_depth TO a8_agent_depth".to_owned(),
                )
                .await?;
            }
            _ => {}
        }

        let traces = Arc::new(Mutex::new(Vec::new()));
        let capture = traces.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || TraceBuffer(capture.clone()))
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::trace!("a8 capture armed");
        let text = 9_000 + i64::try_from(index)?;
        let delivered = deliver_batch(&rig, &channel, &press, text).await;
        drop(guard);
        let traces = String::from_utf8(traces.lock().unwrap().clone())?;
        assert!(
            traces.contains("a8 capture armed"),
            "{case}: live log capture"
        );

        // The press is stored before it is refused, so a failed refusal is logged and answered,
        // and the batch goes on.
        let handled = rig.message(&channel, &text.to_string()).await?.is_some();
        let callback = press["callback_query"]["id"].as_str().context("press id")?;
        let pressed = rig
            .message(&channel, &format!("callback:{callback}"))
            .await?;
        let kept = pressed.is_some();
        if delivered.is_err() || !handled || !kept {
            wrong.push(format!(
                "{case}: batch {delivered:?}, later message stored {handled}, press stored {kept}"
            ));
        }
        let failures: Vec<_> = traces
            .lines()
            .filter(|line| line.contains("communications inbound action failed"))
            .collect();
        let logged = if matches!(case, "not recorded" | "store error") {
            pressed.is_some_and(
                |row| matches!(failures.as_slice(), [line] if line.contains(&row.id.to_string())),
            )
        } else {
            failures.is_empty()
        };
        if !logged {
            wrong.push(format!("{case}: failure lines {failures:?}"));
        }
        // Where no outbound row can be stored, nothing is sent either.
        let told = outbound_rows(&rig, &channel, UNDELIVERED).await?;
        let told: Vec<_> = told.iter().map(|row| &row["status"]).collect();
        let expected = usize::from(case == "store error");
        if told.len() != expected || told.iter().any(|status| **status != "sent") {
            wrong.push(format!("{case}: undelivered notices {told:?}"));
        }
        if rig.config(&channel).await? != stored {
            wrong.push(format!("{case}: the press was not refused"));
        }
        let rows = outbound_rows(&rig, &channel, REFUSED).await?;
        let error = match case {
            "sent" => Value::Null,
            "not sent" => json!("platform call failed"),
            _ => {
                if !rows.is_empty() {
                    wrong.push(format!("{case}: rows {rows:?}"));
                }
                rig.activation.runtime().stop().await;
                continue;
            }
        };
        let status = if case == "sent" { "sent" } else { "failed" };
        match rows.as_slice() {
            [row] if row["status"] == status && row["error"] == error => {
                let id = row["id"].as_str().context("a row id")?;
                let named = traces.lines().filter(|line| line.contains(id)).count();
                if case == "not sent" && named != 1 {
                    wrong.push(format!("{case}: {named} log lines name the row"));
                }
            }
            _ => wrong.push(format!("{case}: rows {rows:?}")),
        }
        rig.activation.runtime().stop().await;
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Row 23.
#[tokio::test]
async fn a_topic_notice_keeps_its_thread_and_leaves_a_row() -> Result<()> {
    let loopback = TelegramLoopback::new().await?;
    let rig = rig(&loopback).await?;
    let project = rig.project().await?;
    let holder: Uuid = rig.session(project, "active", "codex", None).await?;
    let mut channel = telegram_channel("a8-topic-notice", project);
    channel.config_json.insert(
        "telegram_agent_targets".into(),
        json!({"topic:-4212:17": holder}),
    );
    start(&rig, &channel).await?;
    assert_eq!(loopback.calls("sendMessage").len(), 0);
    rig.set_status(holder, "ended").await?;
    rig.activation
        .operator_io()
        .context("operator owner")?
        .session_status_changed(holder)
        .await
        .map_err(sink_failure)?;

    let calls = loopback.calls("sendMessage");
    assert_eq!(calls.len(), 1, "one notice: {calls:?}");
    let plain = |value: &Value| value.to_string().trim_matches('"').to_owned();
    assert_eq!(plain(&calls[0]["chat_id"]), "-4212");
    assert_eq!(
        plain(&calls[0]["message_thread_id"]),
        "17",
        "the topic's thread"
    );
    let rows: Vec<Value> = rig
        .pool
        .get()
        .await?
        .query(
            "SELECT to_jsonb(m) FROM comms_messages m \
             WHERE channel_id = $1 AND direction = 'outbound'",
            &[&channel.id],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let [row] = rows.as_slice() else {
        panic!("one notice row: {rows:?}");
    };
    assert_eq!(row["status"], "sent");
    assert_eq!(row["platform_thread_id"], "17");
    assert_eq!(row["metadata_json"]["platform_destination"], "-4212");
    rig.activation.runtime().stop().await;
    Ok(())
}
