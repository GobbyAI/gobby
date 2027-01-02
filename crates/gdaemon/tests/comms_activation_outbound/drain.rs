//! The end of a lease for outgoing sends: accepted ones get their time, the rest are stored as
//! uncertain, and after a lost lease nothing is written (`outbound.py` `OutboundDelivery.stop`).

use std::time::Duration;

use anyhow::Result;
use gobby_comms::send::{SendError, SendOutcome};
use gobby_daemon::comms_activation::outbound::{NativeSend, SendEnd};
use serde_json::json;
use tokio::time::{Instant, timeout};

use super::fixtures::{Kind, Rig, WAIT, reached};
use super::{BACKOFF, chat, report};

/// Python's texts.
const STOPPING: &str = "Outbound communications are stopping";
const UNCERTAIN: &str = "CancelledError: outbound shutdown deadline expired; delivery uncertain";

const SHORT: Duration = Duration::from_millis(200);
const RECORD: Duration = Duration::from_millis(500);

/// Ends the sends of a lease the daemon gives up: `drain` for what was accepted, then `RECORD`.
async fn end(sender: &NativeSend, drain: Duration) {
    let cut = Instant::now() + drain;
    let record = cut + RECORD;
    sender.close(SendEnd::Drain { cut, record }).await;
}

#[tokio::test]
async fn a_send_that_ends_inside_the_limit_is_stored_sent_before_the_stop_ends() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    for kind in [Kind::Text, Kind::File] {
        let name = format!("s5-inside-{kind:?}");
        let channel = rig.channel(&name, "slack", json!({})).await?;
        let (entered, resume) = rig.peer.hold();
        let mut send = rig.start(kind, &name, None, chat());
        reached(&mut send, &entered).await?;
        let stop = end(&rig.sender, WAIT);
        tokio::pin!(stop);
        let early = timeout(SHORT, &mut stop).await;
        assert!(early.is_err(), "{kind:?}: the stop waits for the send");
        resume.notify_one();
        timeout(WAIT, stop).await?;
        assert_eq!(rig.message(&channel).await?["status"], "sent", "{kind:?}");
        assert!(send.await?.is_sent(), "{kind:?}");
        assert_eq!(rig.events.drain().len(), 1, "{kind:?}");
        rig.sender.open();
    }
    Ok(())
}

/// Where a send is when its time runs out.
#[derive(Clone, Copy, Debug)]
enum At {
    Adapter,
    RateLimit,
}

#[tokio::test]
async fn a_send_that_outlives_the_limit_is_stored_as_uncertain() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    for (kind, at) in [
        (Kind::Text, At::Adapter),
        (Kind::File, At::Adapter),
        (Kind::Text, At::RateLimit),
        (Kind::File, At::RateLimit),
    ] {
        let case = format!("{kind:?} at {at:?}");
        let name = format!("s5-outlives-{kind:?}-{at:?}");
        let channel = rig.channel(&name, "slack", json!({})).await?;
        let before = rig.peer.count();
        let send = match at {
            At::Adapter => {
                let (entered, _) = rig.peer.hold();
                let mut send = rig.start(kind, &name, None, chat());
                reached(&mut send, &entered).await?;
                send
            }
            At::RateLimit => {
                rig.limiter.set_backoff(channel.id, BACKOFF);
                let send = rig.start(kind, &name, None, chat());
                rig.until(&channel, "pending", Some(&send)).await?;
                send
            }
        };
        let started = Instant::now();
        end(&rig.sender, SHORT).await;
        let took = started.elapsed();
        if took < SHORT || took > SHORT + RECORD + Duration::from_millis(300) {
            wrong.push(format!("{case}: the stop took {took:?}"));
        }
        let row = rig.message(&channel).await?;
        if row["status"] != "failed" || row["error"] != UNCERTAIN {
            wrong.push(format!("{case}: row {row}"));
        }
        let called = usize::from(matches!(at, At::Adapter));
        if rig.peer.count() != before + called {
            wrong.push(format!(
                "{case}: {} adapter calls",
                rig.peer.count() - before
            ));
        }
        // A send that goes on answers nothing: its row above already tells.
        if let Ok(answer) = timeout(SHORT, send).await {
            let answer = answer?;
            let error = match &answer.outcome {
                Ok(SendOutcome::Failed { error, .. }) => error.as_deref(),
                _ => None,
            };
            if error != Some(UNCERTAIN) {
                wrong.push(format!("{case}: answer {:?}", answer.outcome));
            }
        } else {
            wrong.push(format!("{case}: the send goes on"));
        }
        let heard = rig.events.drain();
        if !heard.is_empty() {
            wrong.push(format!("{case}: {heard:?}"));
        }
        rig.sender.open();
    }
    report(&wrong);
    Ok(())
}

/// The next lease accepts sends again.
#[tokio::test]
async fn a_send_after_the_stop_began_is_refused_without_a_row() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("s5-refused", "slack", json!({})).await?;
    end(&rig.sender, SHORT).await;
    for kind in [Kind::Text, Kind::File, Kind::Proactive] {
        let answer = rig.send(kind, "s5-refused", chat()).await?;
        assert!(answer.outcome.is_err(), "{kind:?}: {:?}", answer.outcome);
        if kind != Kind::File {
            assert_eq!(answer.outcome, Err(SendError::Raised(STOPPING.into())));
        }
    }
    assert!(rig.messages(&channel).await?.is_empty());
    assert_eq!(rig.peer.count(), 0);

    rig.sender.open();
    assert!(rig.send(Kind::Text, "s5-refused", chat()).await?.is_sent());
    Ok(())
}

/// The row stays pending: it belongs to the daemon that holds the next lease.
#[tokio::test]
async fn after_a_lost_lease_no_send_goes_on_and_nothing_is_written() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let mut wrong = Vec::new();
    for (epoch, at) in [(1, At::RateLimit), (2, At::Adapter)] {
        let name = format!("s5-lost-{at:?}");
        let channel = rig.channel(&name, "slack", json!({})).await?;
        rig.take_lease(epoch).await?;
        let before = rig.peer.count();
        let (entered, resume) = match at {
            At::Adapter => rig.peer.hold(),
            At::RateLimit => {
                rig.limiter.set_backoff(channel.id, SHORT);
                Default::default()
            }
        };
        let mut send = rig.start(Kind::Text, &name, None, chat());
        match at {
            At::Adapter => reached(&mut send, &entered).await?,
            At::RateLimit => {
                rig.until(&channel, "pending", Some(&send)).await?;
            }
        }
        // The fence is still armed, as it is in the daemon's own order.
        let started = Instant::now();
        rig.sender.close(SendEnd::Lost).await;
        if started.elapsed() > RECORD {
            wrong.push(format!("{at:?}: the stop waited for the send"));
        }
        resume.notify_one();
        let answer = timeout(WAIT, send).await??;
        if answer.outcome != Err(SendError::Unknown) {
            wrong.push(format!("{at:?}: answer {:?}", answer.outcome));
        }
        tokio::time::sleep(2 * SHORT).await;
        let row = rig.message(&channel).await?;
        if row["status"] != "pending" {
            wrong.push(format!("{at:?}: row {row}"));
        }
        let called = usize::from(matches!(at, At::Adapter));
        if rig.peer.count() != before + called {
            wrong.push(format!("{at:?}: the adapter was called after the loss"));
        }
        if !rig.events.drain().is_empty() {
            wrong.push(format!("{at:?}: an event was raised"));
        }
        rig.sender.open();
    }
    report(&wrong);
    Ok(())
}

/// A daemon that took over in the meantime keeps its row: only the fence decides the write.
#[tokio::test]
async fn a_cut_send_is_stored_unless_another_daemon_took_the_lease() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    for (epoch, taken, status) in [(1, false, "failed"), (3, true, "pending")] {
        let name = format!("s5-taken-{taken}");
        let channel = rig.channel(&name, "slack", json!({})).await?;
        rig.take_lease(epoch).await?;
        let (entered, _resume) = rig.peer.hold();
        let mut send = rig.start(Kind::Text, &name, None, chat());
        reached(&mut send, &entered).await?;
        if taken {
            rig.supersede(epoch + 1).await?;
        }
        end(&rig.sender, SHORT).await;
        let row = rig.message(&channel).await?;
        assert_eq!(row["status"], status, "taken over: {taken}");
        rig.sender.open();
    }
    Ok(())
}
