use anyhow::Result;
use gobby_comms::model::ChannelConfig;
use gobby_comms::send::SendOutcome;
use serde_json::json;

use super::fixtures::{Kind, Rig, WAIT};
use super::{BACKOFF, chat, report};

async fn reuse_name(rig: &Rig, old: &ChannelConfig) -> Result<ChannelConfig> {
    let renamed = format!("{}-renamed", old.name);
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE comms_channels SET name = $1 WHERE id = $2",
            &[&renamed, &old.id],
        )
        .await?;
    let new = rig.channel(&old.name, &old.channel_type, json!({})).await?;
    // The new row exists, but its adapter has not connected. The active view
    // still contains the retired binding while the rename is in progress.
    rig.channels.put(old, rig.peer.clone());
    Ok(new)
}

#[tokio::test]
async fn a_reused_stored_name_refuses_text_and_file_before_recording() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    for (kind, name) in [(Kind::Text, "old-text"), (Kind::File, "old-file")] {
        let old = rig.channel(name, "slack", json!({})).await?;
        let new = reuse_name(&rig, &old).await?;
        let before = rig.peer.count();
        let answer = rig.send(kind, name, chat()).await?;
        if !matches!(answer.outcome, Ok(SendOutcome::NotFound(_))) {
            wrong.push(format!(
                "{kind:?}: a reused name must answer inactive before recording"
            ));
        }
        for channel in [&old, &new] {
            if !rig.messages(channel).await?.is_empty()
                || !rig.attachments(channel).await?.is_empty()
            {
                wrong.push(format!("{kind:?}: refused send left a database row"));
            }
        }
        if rig.peer.count() != before {
            wrong.push(format!("{kind:?}: refused send called an adapter"));
        }
    }
    if !rig.attachment_root_is_empty()? {
        wrong.push("refused file send left a local copy".to_owned());
    }
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn a_name_reused_during_the_wait_settles_pending_sends_without_calling() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    for (kind, name) in [(Kind::Text, "pending-text"), (Kind::File, "pending-file")] {
        let old = rig.channel(name, "slack", json!({})).await?;
        let before = rig.peer.count();
        rig.limiter.set_backoff(old.id, BACKOFF);
        let send = rig.start(kind, name, None, chat());
        rig.until(&old, "pending", Some(&send)).await?;
        let new = reuse_name(&rig, &old).await?;
        let answer = send.await?;
        if !matches!(answer.outcome, Ok(SendOutcome::Failed { .. })) {
            wrong.push(format!(
                "{kind:?}: changed stored name must refuse the pending send"
            ));
        }
        let row = rig.message(&old).await?;
        if row["status"] != "failed" || row["error"] != "channel is no longer active" {
            wrong.push(format!("{kind:?}: the pending row must settle as inactive"));
        }
        if rig.peer.count() != before || !rig.messages(&new).await?.is_empty() {
            wrong.push(format!("{kind:?}: refusal sent through the reused name"));
        }
    }
    if !rig.attachment_root_is_empty()? {
        wrong.push("refused pending file send left a local copy".to_owned());
    }
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn a_disable_committed_during_the_wait_withholds_the_pending_send() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig
        .channel("disable-during-wait", "slack", json!({}))
        .await?;
    rig.limiter.set_backoff(channel.id, BACKOFF);
    let send = rig.start(Kind::Text, &channel.name, None, chat());
    rig.until(&channel, "pending", Some(&send)).await?;
    let editor = rig.pool.get().await?;
    assert_eq!(
        editor
            .execute(
                "UPDATE comms_channels SET enabled = false WHERE id = $1",
                &[&channel.id],
            )
            .await?,
        1,
    );
    assert!(
        !rig.limiter.backoff_remaining(channel.id).is_zero(),
        "disable must commit before the limiter releases the send",
    );
    assert!(matches!(
        send.await?.outcome,
        Ok(SendOutcome::Failed { .. })
    ));
    let row = rig.message(&channel).await?;
    assert_eq!(row["status"], "failed");
    assert_eq!(row["error"], "channel is no longer active");
    assert_eq!(rig.peer.count(), 0);
    Ok(())
}
