//! One lease of the composed owner: what starts with it, and how turns, sends and channels end
//! with it (`manager.py` `CommunicationsManager.start` and `stop`).

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use gobby_comms::adapter::{
    AdapterCall, ChannelAdapter, FetchedAttachment, InboundAttachment, InboundDelivery,
    InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::send::{CommsSend, SendError, SendOutcome, SendRequest};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::comms_activation::lifetime::{CommsLease, LeaseEnd};
use serde_json::json;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant, sleep, timeout};

use super::super::native_actions::{Native, eventually};
use super::super::questions::{approval, message_of, session_after, stored_session};
use super::super::{WAIT, deliver_telegram_update};
use super::{Host, MEMBER, composed_over, drained};

/// Python's texts.
const STOPPING: &str = "Outbound communications are stopping";
const UNCERTAIN: &str = "CancelledError: outbound shutdown deadline expired; delivery uncertain";

/// Long enough for work that should not happen to show.
const QUIET: Duration = Duration::from_millis(300);
/// How late an end may be on a loaded host.
const LATE: Duration = Duration::from_millis(500);

/// A channel that logs what it is asked, with the number of turns stopped until then.
#[derive(Default)]
struct Probe {
    log: Mutex<Vec<String>>,
    turns: OnceLock<Arc<Host>>,
    /// What a connect or a send waits for; without one it ends at once.
    connect: Option<Notify>,
    send: Option<Notify>,
    sending: Notify,
}

impl Probe {
    fn note(&self, what: &str) {
        let stopped = self
            .turns
            .get()
            .map_or(0, |host| host.stopped.lock().unwrap().len());
        let line = format!("{what}, {stopped} turns stopped");
        self.log.lock().unwrap().push(line);
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn has(&self, what: &str) -> bool {
        self.log().iter().any(|line| line.starts_with(what))
    }
}

/// Logs the end of a send, also when it is dropped.
struct Sending<'a>(&'a Probe);

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.note("send ended");
    }
}

impl ChannelAdapter for Probe {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(&'a self, _: &'a ChannelConfig, _: &'a dyn SecretLookup) -> AdapterCall<'a, ()> {
        Box::pin(async {
            self.note("connect");
            if let Some(release) = &self.connect {
                release.notified().await;
            }
            self.note("ready");
            Ok(())
        })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async {
            self.note("disconnect");
            Ok(())
        })
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        panic!("the fixture receives nothing")
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async {
            self.note("send");
            let _sending = Sending(self);
            self.sending.notify_one();
            if let Some(release) = &self.send {
                release.notified().await;
            }
            Ok(Some("probe-1".into()))
        })
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        panic!("the fixture sends text only")
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        panic!("the fixture receives nothing")
    }
}

type Sent = Result<SendOutcome, SendError>;

/// The composed daemon with its Telegram channel, and a second channel over the probes.
struct Daemon {
    native: Native,
    host: Arc<Host>,
    telegram: ChannelConfig,
    channel: ChannelConfig,
}

impl Daemon {
    async fn new<const N: usize>(
        name: &str,
        probes: [Probe; N],
    ) -> Result<(Self, [Arc<Probe>; N])> {
        let probes = probes.map(Arc::new);
        let adapters = probes.clone().map(|probe| probe as Arc<dyn ChannelAdapter>);
        let (native, host, telegram, _) = composed_over(name, None, adapters).await?;
        for probe in &probes {
            let _ = probe.turns.set(host.clone());
        }
        let mut channel = super::super::channel(&format!("{name}-probe"));
        channel.channel_type = "slack".into();
        native.rig.seed_channel(&channel).await?;
        let daemon = Self {
            native,
            host,
            telegram,
            channel,
        };
        Ok((daemon, probes))
    }

    fn fence(&self) -> Result<WriteFence> {
        let pool = &self.native.rig.pool;
        Ok(pool.capture_fence().write_fence_for(pool)?)
    }

    fn start(&self) -> Result<CommsLease> {
        Ok(CommsLease::start(
            self.native.rig.activation.clone(),
            self.fence()?,
        ))
    }

    fn is_active(&self) -> bool {
        let runtime = self.native.rig.activation.runtime();
        runtime.is_active(&self.channel.name)
    }

    /// Starts the owner, and returns once its channels are connected.
    async fn started(&self) -> Result<CommsLease> {
        let lease = self.start()?;
        eventually("the stored channels connect", async || Ok(self.is_active())).await?;
        Ok(lease)
    }

    fn send(&self) -> JoinHandle<Sent> {
        let sender = self.native.rig.activation.sender().clone();
        let request = SendRequest::Message {
            channel_name: self.channel.name.clone(),
            content: "synthetic".into(),
            session_id: None,
            metadata: json!({"platform_destination": "chat-1"})
                .as_object()
                .cloned(),
            callback_project_id: None,
        };
        tokio::spawn(FenceCapture::carry(
            async move { sender.send(&request).await },
        ))
    }

    /// A send that `probe` holds.
    async fn held(&self, probe: &Probe) -> Result<JoinHandle<Sent>> {
        let send = self.send();
        let arrived = timeout(WAIT, probe.sending.notified()).await;
        arrived.context("the send never reached the channel")?;
        Ok(send)
    }

    /// A chat turn that goes on until it is stopped.
    async fn waiting_turn(&self, id: i64) -> Result<()> {
        session_after(
            &self.native,
            &self.telegram,
            &message_of(MEMBER, id, "wait"),
        )
        .await?;
        self.host.started().await
    }

    async fn refuses_sends(&self) -> Result<bool> {
        let refused = Err(SendError::Raised(STOPPING.into()));
        Ok(timeout(WAIT, self.send()).await?? == refused)
    }

    /// The status and error of the only row sent to the second channel.
    async fn row(&self) -> Result<(String, Option<String>)> {
        let client = self.native.rig.pool.get().await?;
        let row = client
            .query_one(
                "SELECT status, error FROM comms_messages \
                 WHERE channel_id = $1 AND direction = 'outbound'",
                &[&self.channel.id],
            )
            .await?;
        Ok((row.get(0), row.get(1)))
    }
}

/// Each lease starts the channels again. Only once they are there is an owed answer given.
#[tokio::test]
async fn a_lease_connects_the_stored_channels_and_then_gives_the_owed_answer() -> Result<()> {
    let slow = Probe {
        connect: Some(Notify::new()),
        ..Probe::default()
    };
    let probes = [slow, Probe::default(), Probe::default()];
    let (daemon, [first, second, third]) = Daemon::new("life-start", probes).await?;
    let Daemon {
        native,
        host,
        telegram,
        ..
    } = &daemon;
    let session = stored_session(native, telegram, 901).await?;
    drained(native).await?;
    let (_, approve) = approval(native, telegram, session, MEMBER, None).await?;
    let press = approve.pressed(native, MEMBER, MEMBER, None)?;
    deliver_telegram_update(&native.rig, telegram, &press).await?;
    drained(native).await?;
    assert_eq!(host.ran().len(), 1, "no lease was given to the responder");

    let lease = daemon.start()?;
    eventually("the channel connects", async || Ok(first.has("connect"))).await?;
    sleep(QUIET).await;
    assert_eq!(host.ran().len(), 1, "answered before the channels started");
    first
        .connect
        .as_ref()
        .context("a held connect")?
        .notify_one();
    eventually("the owed answer is given", async || {
        Ok(host.ran().len() == 2)
    })
    .await?;
    assert!(daemon.is_active());

    timeout(WAIT, lease.end(LeaseEnd::Lost, None)).await?;
    assert!(first.has("disconnect") && !daemon.is_active());
    let stale = daemon.fence()?;
    native.lease(2).await?;
    let lease = daemon.started().await?;
    assert!(second.has("connect"));
    timeout(WAIT, lease.end(LeaseEnd::Lost, None)).await?;

    native.lease(3).await?;
    let late = CommsLease::start(native.rig.activation.clone(), stale);
    sleep(QUIET).await;
    assert_eq!(
        third.log(),
        [] as [String; 0],
        "a lease that ended connects"
    );
    timeout(WAIT, late.end(LeaseEnd::Lost, None)).await?;
    Ok(())
}

/// A terminal restart ends the services and starts them again under the same lease.
#[tokio::test]
async fn services_that_start_again_under_one_lease_serve_as_before() -> Result<()> {
    let probes = [Probe::default(), Probe::default()];
    let (daemon, [first, second]) = Daemon::new("life-kept", probes).await?;
    let lease = daemon.started().await?;
    timeout(WAIT, lease.end(LeaseEnd::Kept, None)).await?;
    assert!(first.has("disconnect") && !daemon.is_active());
    assert!(daemon.refuses_sends().await?, "a send between the services");

    let lease = daemon.started().await?;
    assert!(second.has("connect"));
    let sent = timeout(WAIT, daemon.send()).await??;
    assert!(matches!(sent, Ok(SendOutcome::Sent(_))), "{sent:?}");
    stored_session(&daemon.native, &daemon.telegram, 901).await?;
    drained(&daemon.native).await?;
    assert_eq!(daemon.native.sent("answer: hello"), 1);
    timeout(WAIT, lease.end(LeaseEnd::Ended, None)).await?;
    Ok(())
}

#[tokio::test]
async fn the_end_stops_the_turns_then_the_sends_and_then_the_channels() -> Result<()> {
    let held = Probe {
        send: Some(Notify::new()),
        ..Probe::default()
    };
    let (daemon, [probe]) = Daemon::new("life-order", [held]).await?;
    let lease = daemon.started().await?;
    daemon.waiting_turn(901).await?;
    let send = daemon.held(&probe).await?;
    timeout(WAIT + LATE, lease.end(LeaseEnd::Ended, None)).await?;
    assert_eq!(
        probe.log(),
        [
            "connect, 0 turns stopped",
            "ready, 0 turns stopped",
            "send, 0 turns stopped",
            "send ended, 1 turns stopped",
            "disconnect, 1 turns stopped",
        ]
    );
    let failed = ("failed".to_owned(), Some(UNCERTAIN.to_owned()));
    assert_eq!(daemon.row().await?, failed);
    let answer = timeout(WAIT, send).await??;
    assert!(
        matches!(answer, Ok(SendOutcome::Failed { .. })),
        "{answer:?}"
    );
    assert!(!daemon.is_active());
    assert!(daemon.refuses_sends().await?);
    Ok(())
}

/// The daemon learns of the loss by its exit, or by the fence that another writer marked.
#[tokio::test]
async fn a_lost_lease_ends_everything_at_once_and_writes_nothing() -> Result<()> {
    for (end, marked) in [(LeaseEnd::Lost, false), (LeaseEnd::Ended, true)] {
        let held = Probe {
            send: Some(Notify::new()),
            ..Probe::default()
        };
        let (daemon, [probe]) = Daemon::new("life-lost", [held]).await?;
        let lease = daemon.started().await?;
        daemon.waiting_turn(901).await?;
        let send = daemon.held(&probe).await?;
        if marked {
            daemon.fence()?.mark_lost();
        }
        let start = Instant::now();
        timeout(WAIT + LATE, lease.end(end, None)).await?;
        let took = start.elapsed();
        assert!(
            took < Duration::from_secs(1) + LATE,
            "{end:?}: took {took:?}"
        );
        assert!(probe.has("disconnect"), "{end:?}");
        assert_eq!(daemon.host.stopped.lock().unwrap().len(), 1, "{end:?}");
        assert_eq!(timeout(WAIT, send).await??, Err(SendError::Unknown));
        assert_eq!(daemon.row().await?, ("pending".into(), None), "{end:?}");
        assert!(daemon.native.sends().is_empty(), "{end:?}: a turn answered");
    }
    Ok(())
}

#[tokio::test]
async fn a_slow_platform_holds_up_neither_the_start_nor_the_end() -> Result<()> {
    let slow = Probe {
        connect: Some(Notify::new()),
        ..Probe::default()
    };
    let (daemon, [probe]) = Daemon::new("life-slow", [slow]).await?;
    let start = Instant::now();
    let lease = daemon.start()?;
    assert!(start.elapsed() < LATE, "the start waited for the platform");
    eventually("the channel connects", async || Ok(probe.has("connect"))).await?;
    timeout(
        Duration::from_secs(1) + LATE,
        lease.end(LeaseEnd::Ended, None),
    )
    .await
    .context("the end waited for the platform")?;
    assert!(!daemon.is_active());
    probe
        .connect
        .as_ref()
        .context("a held connect")?
        .notify_one();
    sleep(QUIET).await;
    assert!(!daemon.is_active(), "a late connect was published");
    assert!(
        !probe.has("ready") || probe.has("disconnect"),
        "a late connection stays open: {:?}",
        probe.log()
    );
    assert!(daemon.refuses_sends().await?, "a late start took sends");
    Ok(())
}

/// A turn whose agent takes longer than the whole time leaves the sends and channels their share.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn an_end_with_little_time_still_records_the_send_it_cut() -> Result<()> {
    const LEFT: Duration = Duration::from_millis(1500);
    let held = Probe {
        send: Some(Notify::new()),
        ..Probe::default()
    };
    let (daemon, [probe]) = Daemon::new("life-short", [held]).await?;
    let lease = daemon.started().await?;
    daemon.waiting_turn(901).await?;
    daemon.host.stops_slowly.store(true, Ordering::SeqCst);
    let _send = daemon.held(&probe).await?;
    let start = Instant::now();
    timeout(WAIT + LATE, lease.end(LeaseEnd::Ended, Some(start + LEFT))).await?;
    let took = start.elapsed();
    assert!(took < LEFT + LATE, "the end passed its bound: {took:?}");
    let failed = ("failed".to_owned(), Some(UNCERTAIN.to_owned()));
    assert_eq!(daemon.row().await?, failed);
    assert!(probe.has("disconnect"));
    Ok(())
}
