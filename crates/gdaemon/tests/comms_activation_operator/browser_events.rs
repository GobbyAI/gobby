//! The browser hears that messages changed, and nothing about them.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use chrono::Utc;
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

const PRIVATE: &str = "synthetic private text";

type Published = (Value, Vec<String>);

/// Records every publish, then refuses it when `broken`.
#[derive(Default)]
struct Browser {
    published: Mutex<Vec<Published>>,
    broken: bool,
}

impl Browser {
    fn new(broken: bool) -> Arc<Self> {
        Arc::new(Self {
            broken,
            ..Self::default()
        })
    }

    fn take(&self) -> Vec<Published> {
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

/// The one publish of a change: the fixed object as the filter and as the only frame.
fn changed() -> Vec<Published> {
    vec![(
        json!({"type": "communications_event"}),
        vec![r#"{"type":"communications_event"}"#.to_owned()],
    )]
}

/// Which sends call which of the two events is
/// `each_send_fires_one_event_after_its_row_is_stored`.
#[tokio::test]
async fn each_send_event_publishes_the_fixed_frame() {
    let message = CommsMessage {
        id: Uuid::new_v4(),
        channel_id: Uuid::new_v4(),
        direction: Direction::Outbound,
        content: PRIVATE.into(),
        created_at: Utc::now(),
        identity_id: None,
        content_type: "text".into(),
        platform_message_id: Some("4801".into()),
        platform_thread_id: None,
        session_id: Some(Uuid::new_v4()),
        status: "sent".into(),
        error: None,
        metadata_json: json!({"platform_destination": "4999"}),
    };
    let file = OutboundFile {
        id: Uuid::new_v4(),
        machine_id: Uuid::new_v4(),
        filename: PRIVATE.into(),
        content_type: "text/plain".into(),
        size_bytes: 1,
    };
    for broken in [false, true] {
        let browser = Browser::new(broken);
        let events = BrowserEvents::new(Some(browser.clone()));
        let text = events.message_sent(&message).await;
        assert_eq!(browser.take(), changed(), "text, broken {broken}");
        let attachment = events.attachment_sent(&message, &file).await;
        assert_eq!(browser.take(), changed(), "file, broken {broken}");
        // The sender logs a refusal.
        assert_eq!((text.is_err(), attachment.is_err()), (broken, broken));
    }
}

#[tokio::test]
async fn a_received_message_and_a_sent_text_tell_the_browser_once_each() -> Result<()> {
    for broken in [false, true] {
        let browser = Browser::new(broken);
        let inputs = OperatorIoInputs {
            publisher: Some(browser.clone()),
            ..Default::default()
        };
        let native = Native::with_inputs(Map::new(), inputs).await?;
        let channel = shared_channel(&native, "browser-events").await?;
        assert_eq!(browser.take(), vec![], "starting a channel changes nothing");

        let update = message_of(4999, 901, PRIVATE);
        deliver_telegram_update(&native.rig, &channel, &update).await?;
        let received = browser.take();

        let request = SendRequest::Message {
            channel_name: channel.name.clone(),
            content: PRIVATE.to_owned(),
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
                "SELECT direction, content, status FROM comms_messages \
                 WHERE channel_id = $1 ORDER BY direction",
                &[&channel.id],
            )
            .await?;
        let rows: Vec<(String, String, String)> = rows
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        assert_eq!(rows.len(), 2, "broken {broken}: {rows:?}");
        assert_eq!(
            (rows[0].0.as_str(), rows[0].1.as_str()),
            ("inbound", PRIVATE)
        );
        assert_eq!(
            (rows[1].0.as_str(), rows[1].1.as_str(), rows[1].2.as_str()),
            ("outbound", PRIVATE, "sent")
        );
        assert_eq!((received, sent), (changed(), changed()), "broken {broken}");
        native.rig.activation.runtime().stop().await;
    }
    Ok(())
}
