use anyhow::{Context, Result};
use serde_json::json;
use uuid::Uuid;

use super::fixtures::channel;
use super::{CHANNEL, CHAT, deliver, fixtures::Rig, private_message};

#[tokio::test]
async fn telegram_reply_resolves_a_live_int4_session() -> Result<()> {
    let rig = Rig::new([])?;
    let telegram = channel(CHANNEL, "telegram");
    let session = Uuid::new_v4();
    rig.seed_channel(&telegram).await?;
    rig.seed_session(session, 21, "active").await?;
    let source = rig.seed_outbound(telegram.id, "4215", CHAT).await?;
    let connection = rig.pool.get().await?;
    let update = "UPDATE comms_messages SET session_id = $2 WHERE id = $1";
    assert_eq!(connection.execute(update, &[&source, &session]).await?, 1);
    let seeded = connection
        .query_one(
            "SELECT message.session_id, stored_session.seq_num, stored_session.status \
             FROM comms_messages AS message \
             JOIN sessions AS stored_session ON stored_session.id = message.session_id \
             WHERE message.id = $1",
            &[&source],
        )
        .await?;
    assert_eq!(seeded.get::<_, Uuid>(0), session);
    assert_eq!(seeded.get::<_, i32>(1), 21);
    assert_eq!(seeded.get::<_, String>(2), "active");
    drop(connection);

    deliver(&rig, &telegram, private_message("4214", CHAT)).await?;
    let query = "SELECT session_id, metadata_json->>'session_route' FROM comms_messages \
                 WHERE channel_id = $1 AND platform_message_id = $2 AND direction = 'inbound'";
    let connection = rig.pool.get().await?;
    let control = connection
        .query_one(query, &[&telegram.id, &"4214"])
        .await?;
    assert_eq!(control.get::<_, Option<Uuid>>(0), None);
    assert_eq!(control.get::<_, Option<String>>(1), None);
    drop(connection);

    let mut reply = private_message("4216", CHAT);
    reply
        .metadata
        .insert("reply_to_message_id".into(), json!("4215"));
    let delivered = deliver(&rig, &telegram, reply).await;
    let connection = rig.pool.get().await?;
    let stored = connection
        .query_opt(query, &[&telegram.id, &"4216"])
        .await?;
    assert_eq!(
        stored.is_some(),
        delivered.is_ok(),
        "reply persistence follows delivery"
    );
    delivered.expect("A2.10: verified reply resolves the live int4 session");
    let row = stored.context("delivered reply persisted")?;
    assert_eq!(row.get::<_, Option<Uuid>>(0), Some(session));
    assert_eq!(row.get::<_, String>(1), "reply");
    Ok(())
}
