//! A store that goes away after a change committed: the adapter follows when it is back.

use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::{Method, StatusCode};
use gobby_comms::adapter::AdapterError;
use gobby_comms::model::ChannelConfig;
use serde_json::{Value, json};

use super::channel_fixtures::{ChannelRig, PRIVATE, Seen, path};
use super::fixtures::{WAIT, take_lease};

const RETRY: Duration = Duration::from_millis(200);

/// Every read of the channels fails from here on.
async fn store_goes(rig: &ChannelRig) -> Result<()> {
    rig.change_schema("ALTER TABLE comms_channels RENAME TO synthetic_away")
        .await
}

async fn store_returns(rig: &ChannelRig) -> Result<()> {
    rig.change_schema("ALTER TABLE synthetic_away RENAME TO comms_channels")
        .await
}

async fn until(what: &'static str, mut done: impl FnMut() -> bool) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context(what)
}

/// A leased daemon whose store went away while a committed update ended the old adapter.
async fn disconnected(name: &str, retry: Duration) -> Result<(ChannelRig, ChannelConfig)> {
    let rig = ChannelRig::retrying(retry).await?;
    take_lease(&rig.pool, 1).await?;
    let channel = rig.stored(name, "slack", json!({})).await?;
    let down = AdapterError::Transient(PRIVATE.into());
    rig.platform.fail(name, down);
    assert!(!rig.runtime.activate_or_retry(&channel).await);
    let (entered, resume) = rig.platform.hold(name);
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .context("the retry never connected")?;
    // The update waits for the connecting retry, between its two reads of the row.
    let update = rig.put(&channel, json!({"config": {"note": "late"}}));
    let outage = async {
        until("the update never ended the retry", || {
            rig.runtime.retry_status(name)["retry_pending"] != true
        })
        .await?;
        store_goes(&rig).await?;
        resume.notify_one();
        Ok(())
    };
    let ((status, body), ()) = tokio::try_join!(update, outage)?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(rig.adapters(), []);
    Ok((rig, channel))
}

#[tokio::test]
async fn a_changed_channel_connects_when_the_store_is_back() -> Result<()> {
    let (rig, channel) = disconnected("recovery-changed", RETRY).await?;
    store_returns(&rig).await?;
    let expected = [(channel.name.clone(), channel.id)];
    until("the channel stayed disconnected", || {
        rig.adapters() == expected
    })
    .await?;
    let connected = rig.platform.connected(channel.id).context("a connect")?;
    assert_eq!(connected.config_json["note"], "late");
    Ok(())
}

#[tokio::test]
async fn a_daemon_without_its_lease_connects_nothing_when_the_store_is_back() -> Result<()> {
    let (rig, _) = disconnected("recovery-unleased", RETRY).await?;
    rig.pool.revoke_fence();
    store_returns(&rig).await?;
    tokio::time::sleep(5 * RETRY).await;
    assert_eq!(rig.adapters(), []);
    Ok(())
}

/// The next lease connects from the stored rows itself, so nothing of the last one may follow.
#[tokio::test]
async fn a_recovery_never_runs_under_a_later_lease() -> Result<()> {
    let (rig, _) = disconnected("recovery-released", RETRY).await?;
    take_lease(&rig.pool, 2).await?;
    rig.platform.drain();
    store_returns(&rig).await?;
    tokio::time::sleep(5 * RETRY).await;
    assert_eq!(rig.platform.drain(), []);
    assert_eq!(rig.adapters(), []);
    Ok(())
}

/// The restart shows a recovery that outlived the stop: it would connect the channel again.
#[tokio::test]
async fn a_runtime_that_stops_ends_a_waiting_recovery() -> Result<()> {
    let retry = Duration::from_secs(1);
    let (rig, channel) = disconnected("recovery-stopped", retry).await?;
    rig.runtime.stop().await;
    store_returns(&rig).await?;
    rig.runtime.start().await?;
    let expected = [(channel.name.clone(), channel.id)];
    assert_eq!(rig.adapters(), expected);
    rig.platform.drain();
    tokio::time::sleep(retry * 2).await;
    assert_eq!(rig.platform.drain(), []);
    assert_eq!(rig.adapters(), expected);
    Ok(())
}

/// A newer change that was applied leaves the older one's retry nothing to do.
#[tokio::test]
async fn a_newer_applied_change_ends_the_recovery_of_an_older_one() -> Result<()> {
    let retry = Duration::from_secs(1);
    let (rig, channel) = disconnected("recovery-superseded", retry).await?;
    store_returns(&rig).await?;
    let newer = json!({"config": {"note": "newer"}});
    let (status, body) = rig.put(&channel, newer).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let expected = [(channel.name.clone(), channel.id)];
    assert_eq!(rig.adapters(), expected);
    rig.platform.drain();
    tokio::time::sleep(retry * 2).await;
    assert_eq!(rig.platform.drain(), []);
    assert_eq!(rig.adapters(), expected);
    Ok(())
}

/// Another channel connects under the name that the recovery wants, and keeps the name's turn.
#[tokio::test]
async fn a_stop_ends_a_recovery_that_waits_for_a_name() -> Result<()> {
    let retry = Duration::from_secs(2);
    let (rig, channel) = disconnected("recovery-renamed", retry).await?;
    store_returns(&rig).await?;
    let holder = rig.stored("recovery-taken", "slack", json!({})).await?;
    let (entered, resume) = rig.platform.hold(&holder.name);
    let update = rig.put(&holder, json!({"config": {"note": "held"}}));
    let stopped = async {
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .context("the holder never connected")?;
        let names = format!(
            "UPDATE comms_channels SET name = 'recovery-moved' WHERE id = '{}'; \
             UPDATE comms_channels SET name = '{}' WHERE id = '{}'",
            holder.id, holder.name, channel.id
        );
        rig.execute(&names).await?;
        tokio::time::sleep(retry * 2).await;
        rig.platform.drain();
        rig.runtime.stop().await;
        // This change needs the channel's turn, which the recovery has until it ends.
        let disable = rig.put(&channel, json!({"enabled": false}));
        let ended = tokio::time::timeout(retry, disable).await;
        resume.notify_one();
        let (status, body) = ended.context("the recovery outlived the stop")??;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(())
    };
    tokio::try_join!(update, stopped)?;
    let connects = |seen: &Seen| matches!(seen, Seen::Connect(seen) if seen.id == channel.id);
    assert!(!rig.platform.drain().iter().any(connects));
    assert_eq!(rig.adapters(), []);
    Ok(())
}

/// The teardown of another channel keeps the runtime's lock while the recovery waits for it.
#[tokio::test]
async fn a_recovery_whose_lease_ends_behind_a_teardown_touches_nothing() -> Result<()> {
    let retry = Duration::from_secs(2);
    let (rig, channel) = undeleted("recovery-queued", retry).await?;
    store_returns(&rig).await?;
    let other = rig.active("recovery-other", "slack", json!({})).await?;
    let (entered, resume) = rig.platform.hold_disconnect(other.id);
    let teardown = async {
        rig.runtime.deactivate(&other.name, Some(&other)).await;
        anyhow::Ok(())
    };
    let successor = async {
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .context("the other channel never disconnected")?;
        tokio::time::sleep(retry * 2).await;
        take_lease(&rig.pool, 2).await?;
        rig.platform.drain();
        resume.notify_one();
        Ok(())
    };
    tokio::try_join!(teardown, successor)?;
    tokio::time::sleep(RETRY).await;
    assert_eq!(rig.platform.drain(), []);
    assert_eq!(rig.adapters(), [(channel.name.clone(), channel.id)]);
    Ok(())
}

/// A leased daemon whose store went away while a committed deletion was to end the adapter.
async fn undeleted(name: &str, retry: Duration) -> Result<(ChannelRig, ChannelConfig)> {
    let rig = ChannelRig::retrying(retry).await?;
    take_lease(&rig.pool, 1).await?;
    let channel = rig.active(name, "slack", json!({})).await?;
    let (entered, resume) = rig.platform.hold(&channel.name);
    let update = rig.put(&channel, json!({"config": {"note": "first"}}));
    let route = path(&channel);
    let outage = async {
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .context("the update never connected")?;
        // The deletion commits and then waits for the update to end.
        let delete = rig.ask(Method::DELETE, &route, Value::Null);
        let leave = async {
            tokio::time::timeout(WAIT, async {
                while !rig.row(channel.id).await?.is_null() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                anyhow::Ok(())
            })
            .await
            .context("the channel was never deleted")??;
            store_goes(&rig).await?;
            resume.notify_one();
            Ok(())
        };
        Ok(tokio::try_join!(delete, leave)?.0)
    };
    let (_, (status, body)) = tokio::try_join!(update, outage)?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(rig.adapters(), [(channel.name.clone(), channel.id)]);
    Ok((rig, channel))
}

/// The channel is gone, so no later request could end its adapter.
#[tokio::test]
async fn a_deleted_channel_disconnects_when_the_store_is_back() -> Result<()> {
    let (rig, _) = undeleted("recovery-deleted", RETRY).await?;
    store_returns(&rig).await?;
    until("the deleted channel stayed connected", || {
        rig.adapters().is_empty()
    })
    .await
}

/// A leased daemon whose channel waits for its connection retry.
async fn retrying(name: &str, retry: Duration) -> Result<(ChannelRig, ChannelConfig)> {
    let rig = ChannelRig::retrying(retry).await?;
    take_lease(&rig.pool, 1).await?;
    let channel = rig.stored(name, "slack", json!({})).await?;
    let down = AdapterError::Transient(PRIVATE.into());
    rig.platform.fail(name, down);
    assert!(!rig.runtime.activate_or_retry(&channel).await);
    assert_eq!(rig.runtime.retry_status(name)["retry_pending"], true);
    rig.platform.drain();
    Ok((rig, channel))
}

/// The channels that connected since the platform was last drained.
fn connects(rig: &ChannelRig) -> Vec<ChannelConfig> {
    let connected = |seen| match seen {
        Seen::Connect(channel) => Some(channel),
        Seen::Disconnect(_) => None,
    };
    rig.platform
        .drain()
        .into_iter()
        .filter_map(connected)
        .collect()
}

#[tokio::test]
async fn a_scheduled_retry_does_nothing_once_its_lease_ended() -> Result<()> {
    let retry = Duration::from_secs(1);
    for succeeded in [false, true] {
        let (rig, channel) = retrying("lease-retry", retry).await?;
        if succeeded {
            take_lease(&rig.pool, 2).await?;
        } else {
            rig.pool.revoke_fence();
        }
        until("the retry never ended", || {
            rig.runtime.retry_status(&channel.name)["retry_pending"] != true
        })
        .await?;
        assert_eq!(rig.platform.drain(), [], "succeeded: {succeeded}");
        assert_eq!(rig.adapters(), [], "succeeded: {succeeded}");
    }
    Ok(())
}

/// The lease ends while the old adapter disconnects, so the update may not connect the new one.
#[tokio::test]
async fn the_next_lease_connects_a_channel_that_the_last_one_left_disconnected() -> Result<()> {
    let rig = ChannelRig::retrying(RETRY).await?;
    take_lease(&rig.pool, 1).await?;
    let channel = rig.active("lease-between", "slack", json!({})).await?;
    let (entered, resume) = rig.platform.hold_disconnect(channel.id);
    let update = async {
        let (status, body) = rig
            .put(&channel, json!({"config": {"note": "late"}}))
            .await?;
        assert!(status.is_server_error(), "{status} {body}");
        Ok(())
    };
    let successor = async {
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .context("the update never disconnected the channel")?;
        take_lease(&rig.pool, 2).await?;
        resume.notify_one();
        anyhow::Ok(())
    };
    tokio::try_join!(update, successor)?;
    assert_eq!(connects(&rig), []);
    assert_eq!(rig.adapters(), []);
    rig.runtime.start().await?;
    let connected = connects(&rig);
    assert_eq!(connected.len(), 1);
    assert_eq!(connected[0].config_json["note"], "late");
    assert_eq!(rig.adapters(), [(channel.name.clone(), channel.id)]);
    Ok(())
}

/// The last lease's retry is still connecting when the next lease starts the channels.
#[tokio::test]
async fn the_next_lease_connects_a_channel_whose_retry_is_still_connecting() -> Result<()> {
    let (rig, channel) = retrying("lease-connecting", RETRY).await?;
    let (entered, resume) = rig.platform.hold(&channel.name);
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .context("the retry never connected")?;
    take_lease(&rig.pool, 2).await?;
    rig.platform.drain();
    let start = async { rig.runtime.start().await.context("the start failed") };
    let release = async {
        tokio::time::sleep(RETRY).await;
        resume.notify_one();
        Ok(())
    };
    tokio::try_join!(start, release)?;
    assert_eq!(connects(&rig).len(), 1);
    assert_eq!(rig.adapters(), [(channel.name.clone(), channel.id)]);
    Ok(())
}

/// The last lease could not end the deleted channel's adapter any more.
#[tokio::test]
async fn the_next_lease_ends_the_adapter_of_a_deleted_channel() -> Result<()> {
    let (rig, _) = undeleted("lease-deleted", RETRY).await?;
    take_lease(&rig.pool, 2).await?;
    store_returns(&rig).await?;
    rig.runtime.start().await?;
    assert_eq!(rig.adapters(), []);
    Ok(())
}

/// The teardown of another channel keeps the runtime's lock while the start waits for it.
#[tokio::test]
async fn a_start_whose_lease_ends_behind_a_teardown_touches_nothing() -> Result<()> {
    let rig = ChannelRig::retrying(RETRY).await?;
    take_lease(&rig.pool, 1).await?;
    let kept = rig.active("lease-kept", "slack", json!({})).await?;
    let other = rig.active("lease-other", "slack", json!({})).await?;
    let (entered, resume) = rig.platform.hold_disconnect(other.id);
    let teardown = async {
        rig.runtime.deactivate(&other.name, Some(&other)).await;
        anyhow::Ok(())
    };
    let queued = async {
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .context("the other channel never disconnected")?;
        rig.platform.drain();
        let start = async { rig.runtime.start().await.context("the start failed") };
        let end = async {
            tokio::time::sleep(RETRY).await;
            take_lease(&rig.pool, 2).await?;
            resume.notify_one();
            Ok(())
        };
        tokio::try_join!(start, end)?;
        Ok(())
    };
    tokio::try_join!(teardown, queued)?;
    assert_eq!(rig.platform.drain(), []);
    assert_eq!(rig.adapters(), [(kept.name.clone(), kept.id)]);
    Ok(())
}

#[tokio::test]
async fn a_start_whose_lease_ends_while_it_connects_leaves_nothing_connected() -> Result<()> {
    let rig = ChannelRig::retrying(RETRY).await?;
    take_lease(&rig.pool, 1).await?;
    let channel = rig.stored("lease-start", "slack", json!({})).await?;
    let (entered, resume) = rig.platform.hold(&channel.name);
    let start = async { rig.runtime.start().await.context("the start failed") };
    let end = async {
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .context("the start never connected")?;
        take_lease(&rig.pool, 2).await?;
        resume.notify_one();
        Ok(())
    };
    tokio::try_join!(start, end)?;
    assert_eq!(rig.adapters(), []);
    Ok(())
}
