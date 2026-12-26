//! A store that goes away after a change committed: the adapter follows when it is back.

use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::{Method, StatusCode};
use gobby_comms::adapter::AdapterError;
use gobby_comms::model::ChannelConfig;
use serde_json::{Value, json};

use super::channel_fixtures::{ChannelRig, PRIVATE, path};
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

/// The channel is gone, so no later request could end its adapter.
#[tokio::test]
async fn a_deleted_channel_disconnects_when_the_store_is_back() -> Result<()> {
    let rig = ChannelRig::retrying(RETRY).await?;
    take_lease(&rig.pool, 1).await?;
    let channel = rig.active("recovery-deleted", "slack", json!({})).await?;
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
    store_returns(&rig).await?;
    until("the deleted channel stayed connected", || {
        rig.adapters().is_empty()
    })
    .await
}
