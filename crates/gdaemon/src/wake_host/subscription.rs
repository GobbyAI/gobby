use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use gobby_core::postgres_pool::Pool;
use gobby_terminals::composer_ledger::{ComposerLedger, HostEvent, HostResume};
use gobby_terminals::control::{ControlClient, HostEventKind};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::settle::HostForward;
use super::{LedgerProbe, load_ledger};

pub(super) const RETRY: Duration = Duration::from_millis(250);
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The process slot shared with the hook door when the native host is owned.
#[derive(Default)]
pub(crate) struct NativeComposerLedger(pub Arc<Mutex<ComposerLedger>>);

/// Owns the subscription in either the hook door or the native host lease.
pub(crate) struct ComposerFeed(Option<JoinHandle<()>>);

impl ComposerFeed {
    #[cfg(unix)]
    pub(crate) async fn run_owned(
        ledger: &Mutex<ComposerLedger>,
        options: &gobby_terminals::host::HostOptions,
        forward: &mut HostForward,
    ) {
        run(ledger, forward, || async {
            Ok(gobby_terminals::host::open_control(options).await?.0)
        })
        .await;
    }

    pub(crate) fn start(
        home: PathBuf,
        pool: Arc<Pool>,
        machine: Uuid,
    ) -> (Self, Arc<Mutex<ComposerLedger>>, Arc<LedgerProbe>) {
        Self::attach(&home, |ledger| {
            #[cfg(unix)]
            let job = {
                let home = home.clone();
                Some(tokio::spawn(async move {
                    use gobby_terminals::host::{HostOptions, open_control};

                    let options = match HostOptions::from_pool(&pool, &home, machine.to_string())
                        .await
                    {
                        Ok(Some(options)) => options,
                        Ok(None) => return,
                        Err(_) => {
                            tracing::warn!(target: super::TARGET, "Composer feed could not read host settings");
                            return;
                        }
                    };
                    run(&ledger, &mut HostForward::default(), || async {
                        Ok(open_control(&options).await?.0)
                    })
                    .await;
                }))
            };
            #[cfg(not(unix))]
            let job = {
                let _ = (pool, machine, ledger);
                None
            };
            job
        })
    }

    pub(super) fn attach(
        home: &Path,
        start: impl FnOnce(Arc<Mutex<ComposerLedger>>) -> Option<JoinHandle<()>>,
    ) -> (Self, Arc<Mutex<ComposerLedger>>, Arc<LedgerProbe>) {
        let ledger = Arc::new(Mutex::new(load_ledger(home)));
        let probe = Arc::new(LedgerProbe(Arc::clone(&ledger)));
        let job = start(Arc::clone(&ledger));
        (Self(job), ledger, probe)
    }
}

impl Drop for ComposerFeed {
    fn drop(&mut self) {
        if let Some(job) = &self.0 {
            job.abort();
        }
    }
}

#[cfg(any(unix, test))]
pub(super) async fn run<S, F, Connect>(
    ledger: &Mutex<ComposerLedger>,
    forward: &mut HostForward,
    mut connect: Connect,
) where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = Result<ControlClient<S>>>,
    Connect: FnMut() -> F,
{
    loop {
        if let Ok(mut client) = connect().await {
            let _ = follow(ledger, forward, &mut client).await;
        }
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(any(unix, test))]
pub(super) async fn follow<S: AsyncRead + AsyncWrite + Unpin>(
    ledger: &Mutex<ComposerLedger>,
    forward: &mut HostForward,
    client: &mut ControlClient<S>,
) -> Result<()> {
    let result = receive(ledger, forward, client).await;
    forward.lost();
    ledger.lock().await.await_subscription();
    result
}

#[cfg(any(unix, test))]
async fn receive<S: AsyncRead + AsyncWrite + Unpin>(
    ledger: &Mutex<ComposerLedger>,
    forward: &mut HostForward,
    client: &mut ControlClient<S>,
) -> Result<()> {
    let since = {
        let mut ledger = ledger.lock().await;
        ledger.await_subscription();
        ledger
            .host_cursor()
            .and_then(|(epoch, seq)| (client.host_epoch() == Some(epoch)).then_some(seq))
    };
    let ack = tokio::time::timeout(SUBSCRIBE_TIMEOUT, client.subscribe_events(since)).await??;
    let changed = ack
        .composer_gap
        .as_ref()
        .map(|ids| ids.iter().map(String::as_str).collect::<Vec<_>>());
    ledger.lock().await.resume_host(HostResume {
        epoch: &ack.epoch,
        seq: ack.seq,
        since,
        gap: ack.gap,
        composer_floor: ack.composer_floor,
        composer_gap: changed.as_deref(),
    });
    forward.subscribed(&ack.epoch);
    let mut cursor = since
        .filter(|since| !ack.gap && *since <= ack.seq)
        .unwrap_or(ack.seq);
    loop {
        let event = client.next_event().await?;
        ensure!(event.epoch == ack.epoch, "composer event changed epoch");
        ensure!(
            cursor.checked_add(1) == Some(event.seq),
            "composer event sequence is not contiguous"
        );
        cursor = event.seq;
        forward.event(&event);
        let activity = match &event.kind {
            HostEventKind::ControlWrite {
                terminal_id,
                connection_id,
                ..
            } => HostEvent::ControlWrite {
                terminal_id,
                connection_id,
            },
            HostEventKind::TerminalExited { terminal_id, .. } => HostEvent::Exited { terminal_id },
            HostEventKind::HostUpgradeFailed => HostEvent::Control,
            HostEventKind::InputActivity {
                terminal_id,
                composer,
                interrupt,
                submit,
                ..
            } => HostEvent::Input {
                terminal_id,
                effect: composer.effect,
                interrupt: interrupt.is_some(),
                submit: Some(*submit),
                edits: composer.edits(),
            },
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        ComposerLedger::observe_received_event(
            ledger,
            &event.epoch,
            event.seq,
            activity,
            now.as_secs_f64(),
        )
        .await;
    }
}
