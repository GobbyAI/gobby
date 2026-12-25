//! Row 5 of A8: an email attachment that names no destination goes to the channel's default
//! recipient.

use std::os::unix::fs::DirBuilderExt;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::http::StatusCode;
use gobby_comms::attachment_send::{AttachmentOutcome, AttachmentSend, AttachmentSendRequest};
use gobby_comms::inbound::files::AttachmentRoot;
use gobby_comms::model::CommsMessage;
use gobby_comms::outbound::OutboundFile;
use gobby_comms::rate_limiter::{DEFAULT_BURST, DEFAULT_RATE_PER_MINUTE, TokenBucketRateLimiter};
use gobby_comms::threads::{MAX_THREADS, ThreadMap};
use gobby_core::family::ConfigEpoch;
use gobby_daemon::comms_activation::attachment_delivery::{
    AttachmentDelivery, DeliveryParts, DeliverySend,
};
use gobby_daemon::comms_activation::outbound::{
    EventCall, NativeSend, NativeSendParts, OutboundEvents,
};
use serde_json::json;
use tokio::sync::watch;
use tokio::time::timeout;
use uuid::Uuid;

use super::test_smtp::FakeSmtp;
use super::{
    CHANNEL, ConfiguredEndpoint, ISSUED_TOKEN, TokenServer, WAIT, oauth_channel, oauth_rig,
};

const RECIPIENT: &str = "default-reader@example.test";

struct Unheard;

impl OutboundEvents for Unheard {
    fn message_sent<'a>(&'a self, _: &'a CommsMessage) -> EventCall<'a> {
        Box::pin(async { Ok(()) })
    }

    fn attachment_sent<'a>(&'a self, _: &'a CommsMessage, _: &'a OutboundFile) -> EventCall<'a> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn an_email_attachment_without_a_destination_reaches_the_default_recipient() -> Result<()> {
    let smtp = FakeSmtp::serve([]);
    let answer = json!({"access_token": ISSUED_TOKEN, "expires_in": 3600});
    let token = TokenServer::start(StatusCode::OK, answer.to_string()).await?;
    let configured = ConfiguredEndpoint::bind()?;
    let rig = oauth_rig(&token).await?;
    let mut channel = oauth_channel(&smtp, &configured)?;
    channel
        .config_json
        .insert("default_recipient".into(), json!(RECIPIENT));
    rig.seed_channel(&channel).await?;
    let runtime = rig.activation.runtime();
    let activated = timeout(WAIT, runtime.activate(&channel)).await?;
    assert_eq!(activated.map_err(|error| error.to_string()), Ok(()));

    let home = tempfile::tempdir()?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(home.path().join("comms_attachments"))?;
    let root = home.path().canonicalize()?;
    let (_config, config) = watch::channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::default(),
    });
    // A file row names a known machine.
    let [owner, machine_id] = std::array::from_fn(|_| Uuid::new_v4());
    rig.pool
        .get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{owner}', '{owner}@fixture.test', 'Fixture', 'x'); \
             INSERT INTO machines (id, hostname, owner_user_id) \
             VALUES ('{machine_id}', '{machine_id}', '{owner}');"
        ))
        .await?;
    let channels = Arc::new(runtime.clone());
    let sender = NativeSend::new(NativeSendParts {
        pool: rig.pool.clone(),
        machine_id,
        channels: channels.clone(),
        config: config.clone(),
        limiter: Arc::new(TokenBucketRateLimiter::new(
            DEFAULT_RATE_PER_MINUTE,
            DEFAULT_BURST,
            WAIT,
        )?),
        threads: Arc::new(Mutex::new(ThreadMap::new(MAX_THREADS))),
        events: Arc::new(Unheard),
    });
    let files = AttachmentRoot::open(&root).context("open the attachment root")?;
    let delivery = AttachmentDelivery::with_sender(
        DeliveryParts {
            pool: rig.pool.clone(),
            channels,
            files: Arc::new(files),
            config,
            machine_id: machine_id.to_string(),
        },
        sender,
    );
    let request = AttachmentSendRequest {
        channel_name: CHANNEL.into(),
        bytes: b"synthetic file".to_vec(),
        source_name: "note.txt".into(),
        filename: None,
        content_type: "text/plain".into(),
        caption: "synthetic caption".into(),
        session_id: None,
        metadata: None,
    };
    let send = DeliverySend::new(Arc::new(delivery));
    let answer = timeout(WAIT, send.send_attachment(&request)).await?;
    assert!(
        matches!(answer, Ok(AttachmentOutcome::Sent { .. })),
        "{answer:?}"
    );

    let rows = rig.stored(channel.id).await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], "sent");
    let sessions = smtp.finish();
    let delivered: Vec<_> = sessions
        .iter()
        .filter(|session| session.data.is_some())
        .flat_map(|session| &session.commands)
        .filter(|command| command.starts_with("RCPT TO:"))
        .collect();
    assert_eq!(delivered.len(), 1, "one recipient: {delivered:?}");
    assert!(
        delivered[0].contains(&format!("<{RECIPIENT}>")),
        "{delivered:?}"
    );
    Ok(())
}
