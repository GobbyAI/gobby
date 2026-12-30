//! The native owner publishes the communications events that Python publishes.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_comms::model::{CommsMessage, Direction};
use gobby_comms::outbound::OutboundFile;
use gobby_comms::send::{CommsSend, SendOutcome, SendRequest};
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_daemon::comms_activation::OperatorIoInputs;
use gobby_daemon::comms_activation::outbound::{BrowserEvents, OutboundEvents};
use serde_json::{Map, Value, json};
use tokio::time::timeout;
use uuid::Uuid;

use super::native_actions::Native;
use super::questions::{message_of, shared_channel};
use super::{WAIT, deliver_telegram_update};

/// What Python published for a sent text and for a sent file.
const TEXT_SENT: &str =
    include_str!("../../../../tests/contracts/v3/comms_ext_send_message_event.json");
const FILE_SENT: &str =
    include_str!("../../../../tests/contracts/v3/comms_ext_attachment_event.json");

type Published = (Value, Vec<String>);

/// Records every publish, then refuses it when `broken`.
#[derive(Default)]
pub(super) struct Browser {
    published: Mutex<Vec<Published>>,
    broken: bool,
}

impl Browser {
    pub(super) fn new(broken: bool) -> Arc<Self> {
        Arc::new(Self {
            broken,
            ..Self::default()
        })
    }

    pub(super) fn take(&self) -> Vec<Published> {
        std::mem::take(&mut self.published.lock().unwrap())
    }
}

impl FramePublisher for Browser {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        let mut published = self.published.lock().unwrap();
        published.push((filter.clone(), frames));
        if self.broken {
            return Err(PublishRefused);
        }
        Ok(())
    }
}

fn recorded(case: &str) -> Value {
    let case: Value = serde_json::from_str(case).unwrap();
    let frame = case["side_effects"][1]["recorded"][0].clone();
    assert_eq!(frame["type"], "communications_event");
    frame
}

/// The recorded message under a new id.
fn message_from(frame: &Value) -> CommsMessage {
    let message = &frame["message"];
    let text = |key: &str| message[key].as_str().map(str::to_owned);
    CommsMessage {
        id: Uuid::new_v4(),
        channel_id: text("channel_id").unwrap().parse().unwrap(),
        direction: Direction::Outbound,
        content: text("content").unwrap(),
        created_at: Utc::now(),
        identity_id: None,
        content_type: text("content_type").unwrap(),
        platform_message_id: text("platform_message_id"),
        platform_thread_id: None,
        session_id: None,
        status: text("status").unwrap(),
        error: None,
        metadata_json: message["metadata_json"].clone(),
    }
}

/// The only frame of the only publish. Subscriptions read the same object.
pub(super) fn only_frame(published: &[Published], what: &str) -> Value {
    let [(filter, frames)] = published else {
        panic!("{what}: one publish, got {published:?}");
    };
    let [frame] = frames.as_slice() else {
        panic!("{what}: one frame, got {frames:?}");
    };
    let frame: Value = serde_json::from_str(frame).unwrap();
    assert_eq!(filter, &frame, "{what}");
    frame
}

/// Moves a time that the native owner sets itself into `expected`, once it reads as one.
fn accept_time(expected: &mut Value, actual: &Value) {
    let time = actual.as_str().expect("a time");
    assert!(time.ends_with("+00:00"), "Python's UTC form: {time}");
    DateTime::parse_from_rfc3339(time).expect("a time");
    *expected = actual.clone();
}

/// Which sends call which event is `each_send_fires_one_event_after_its_row_is_stored`.
#[tokio::test]
async fn each_message_event_publishes_the_frame_python_publishes() {
    for broken in [false, true] {
        let browser = Browser::new(broken);
        let events = BrowserEvents::new(Some(browser.clone()));

        let mut expected = recorded(TEXT_SENT);
        let message = message_from(&expected);
        expected["message"]["id"] = json!(message.id);
        expected["message"]["created_at"] = json!(message.python_created_at());
        let sent = events.message_sent(&message).await;
        let frame = only_frame(&browser.take(), "text");
        accept_time(&mut expected["timestamp"], &frame["timestamp"]);
        assert_eq!(frame, expected, "text");

        let received = events.message_received(&message);
        let frame = only_frame(&browser.take(), "received");
        expected["event"] = json!("comms.message_received");
        accept_time(&mut expected["timestamp"], &frame["timestamp"]);
        assert_eq!(frame, expected, "received");

        let mut expected = recorded(FILE_SENT);
        let message = message_from(&expected);
        let file = OutboundFile {
            id: Uuid::new_v4(),
            machine_id: Uuid::new_v4(),
            filename: "corpus-events.txt".into(),
            content_type: "text/plain".into(),
            size_bytes: 29,
        };
        expected["message"]["id"] = json!(message.id);
        expected["message"]["created_at"] = json!(message.python_created_at());
        expected["attachment"]["id"] = json!(file.id);
        expected["attachment"]["message_id"] = json!(message.id);
        expected["attachment"]["machine_id"] = json!(file.machine_id);
        let attachment = events.attachment_sent(&message, &file).await;
        let frame = only_frame(&browser.take(), "file");
        accept_time(&mut expected["timestamp"], &frame["timestamp"]);
        accept_time(
            &mut expected["attachment"]["created_at"],
            &frame["attachment"]["created_at"],
        );
        assert_eq!(frame, expected, "file");

        // The caller logs a refusal.
        let refused = [sent.is_err(), received.is_err(), attachment.is_err()];
        assert_eq!(refused, [broken; 3]);
    }
}

#[tokio::test]
async fn a_received_message_and_a_sent_text_publish_one_event_each() -> Result<()> {
    const TEXT: &str = "synthetic text";
    for broken in [false, true] {
        let browser = Browser::new(broken);
        let inputs = OperatorIoInputs {
            publisher: Some(browser.clone()),
            ..Default::default()
        };
        let native = Native::with_inputs(Map::new(), inputs, []).await?;
        let channel = shared_channel(&native, "browser-events").await?;
        assert_eq!(browser.take(), vec![], "starting a channel changes nothing");

        let update = message_of(4999, 901, TEXT);
        deliver_telegram_update(&native.rig, &channel, &update).await?;
        let received = browser.take();

        let request = SendRequest::Message {
            channel_name: channel.name.clone(),
            content: TEXT.to_owned(),
            session_id: None,
            callback_project_id: None,
            metadata: Some(Map::from_iter([(
                "platform_destination".to_owned(),
                json!("4999"),
            )])),
        };
        let outcome = timeout(WAIT, native.rig.activation.sender().send(&request)).await?;
        let sent = browser.take();
        assert!(
            matches!(outcome, Ok(SendOutcome::Sent(_))),
            "broken {broken}"
        );

        let client = native.rig.pool.get().await?;
        let rows = client
            .query(
                "SELECT id, direction, content, status FROM comms_messages \
                 WHERE channel_id = $1 ORDER BY direction",
                &[&channel.id],
            )
            .await?;
        let stored: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!([
                    row.get::<_, Uuid>(0),
                    row.get::<_, String>(1),
                    row.get::<_, String>(2),
                    row.get::<_, String>(3),
                ])
            })
            .collect();
        assert_eq!(stored.len(), 2, "broken {broken}: {stored:?}");
        assert_eq!(
            (&stored[0][1], &stored[0][2]),
            (&json!("inbound"), &json!(TEXT))
        );
        assert_eq!(
            (&stored[1][1], &stored[1][3]),
            (&json!("outbound"), &json!("sent"))
        );

        for (published, event, row) in [
            (received, "comms.message_received", &stored[0]),
            (sent, "comms.message_sent", &stored[1]),
        ] {
            let frame = only_frame(&published, event);
            let message = &frame["message"];
            assert_eq!(frame["event"], event, "broken {broken}");
            assert_eq!(
                &json!([
                    message["id"],
                    message["direction"],
                    message["content"],
                    message["status"]
                ]),
                row,
                "broken {broken}"
            );
        }
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}
