//! Hooks of one session run one after another, handler included. Another session's hooks run
//! beside them.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{LaneOverrides, TurnComposer};
use gobby_daemon::hook_handlers::composer::provider_recovery::WakeBinding;
use gobby_ingress::adapter_execution::AdapterExecution;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::engine::driver::AdmissionRelease;
use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::timeout;
use uuid::Uuid;

use super::{
    Delivery, EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, SESSION, allow, binding, uuid,
};

const OTHER: &str = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";
const OTHER_EXTERNAL: &str = "claude-external-2";
/// How long an expected step may take. The whole row stays well under the adapter timeout (26 s
/// by default), so that timeout never ends the blocked hook.
const STEP: Duration = Duration::from_secs(5);
/// How long the second hook gets to start wrongly.
const QUIET: Duration = Duration::from_millis(500);

#[derive(Debug, PartialEq, Eq)]
enum Hold {
    Started(Uuid),
    Ended(Uuid),
}

/// A turn composer that reports each provider-limit hold. The first waits for `release`.
struct BlockedComposer {
    holds: mpsc::UnboundedSender<Hold>,
    blocked: AtomicBool,
    release: Semaphore,
}

fn done<'a>() -> BoxFut<'a, Result<()>> {
    Box::pin(async { Ok(()) })
}

impl TurnComposer for BlockedComposer {
    fn hold<'a>(&'a self, binding: WakeBinding<'a>, reason: BlockReason) -> BoxFut<'a, Result<()>> {
        Box::pin(async move {
            if reason != BlockReason::ProviderLimit {
                return Ok(());
            }
            self.holds.send(Hold::Started(binding.session))?;
            if !self.blocked.swap(true, Ordering::SeqCst) {
                self.release.acquire().await?.forget();
            }
            self.holds.send(Hold::Ended(binding.session))?;
            Ok(())
        })
    }

    fn submitted<'a>(&'a self, _: WakeBinding<'a>, _: DateTime<Utc>) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn queued_submitted<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn clear_submit<'a>(&'a self, _: WakeBinding<'a>, _: DateTime<Utc>) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn open_wait<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn close_wait<'a>(&'a self, _: WakeBinding<'a>, _: WaitResolution) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn begin<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<Option<TurnTransition>>> {
        Box::pin(async { Ok(None) })
    }

    fn resume<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnEvidence,
        _: Option<ResumedTool>,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn end<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnDisposition,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn enter<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: WaitKind,
        _: &'a str,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn resolve<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a str,
        _: WaitResolution,
        _: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        done()
    }

    fn generation<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, Result<Option<i64>>> {
        Box::pin(async { Ok(None) })
    }
}

/// A session's admission as the front door's per-session table hands it out (gingress
/// execute.rs): taken before the adapter starts and held until it returns, unless the pass
/// releases it early.
struct Seat(Option<OwnedSemaphorePermit>);

impl AdmissionRelease for Seat {
    fn release(&mut self) {
        self.0.take();
    }
}

struct Blocking(Arc<BlockedComposer>);

impl LaneOverrides for Blocking {
    fn turns(&self) -> Option<Arc<dyn TurnComposer>> {
        Some(self.0.clone())
    }
}

/// A StopFailure over the provider's usage limit, which holds the session's composer.
fn usage_limit(hub: &Hub, session: &str, external: &str) -> Delivery {
    let input = json!({
        "session_id": external,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "StopFailure",
        "error": "usage_limit",
    });
    Delivery::claude("stop-failure", EpochScope::Local, input).header(session)
}

/// Seat order (FAIL at RED: the door reaches no stop handler, and the rule driver frees the
/// session's slot when its pass ends, before the handler runs). While one hook's handler is held
/// up, the session's next hook does not start its own, and another session's hook completes. The
/// fixture pass releases its admission when it ends, as the native driver does. Each delivery
/// holds its session's admission as the front door hands it out, so the next hook of a session
/// starts only once the door gives the slot back.
#[test]
fn a_sessions_next_handler_waits_for_the_one_before() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(OTHER, OTHER_EXTERNAL, HUB, "claude", PROJECT)?;
    let (session, other) = (uuid(SESSION)?, uuid(OTHER)?);
    let (holds, mut seen) = mpsc::unbounded_channel();
    let composer = Arc::new(BlockedComposer {
        holds,
        blocked: AtomicBool::new(false),
        release: Semaphore::new(0),
    });
    let door = Arc::new(binding(
        &hub,
        Parts {
            lanes: Some(Arc::new(Blocking(Arc::clone(&composer)))),
            ..Parts::with(&Recorder::releasing(allow))
        },
    ));
    let seats = [
        (SESSION, Arc::new(Semaphore::new(1))),
        (OTHER, Arc::new(Semaphore::new(1))),
    ];
    let deliver = |delivery: Delivery| {
        let door = Arc::clone(&door);
        let seat = seats
            .iter()
            .find(|(id, _)| delivery.header.as_deref() == Some(*id))
            .map(|(_, seat)| Arc::clone(seat));
        async move {
            let seat = seat.context("the delivery names no seat")?;
            let mut admitted = delivery.admitted();
            admitted.admission = Box::new(Seat(Some(seat.acquire_owned().await?)));
            door.execute(admitted)
                .await
                .map(drop)
                .map_err(|error| anyhow!("door refused: {error:?}"))
        }
    };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let first = tokio::spawn(deliver(usage_limit(&hub, SESSION, EXTERNAL)));
            let started = timeout(STEP, seen.recv())
                .await
                .context("the first hook's handler never held the composer")?;
            assert_eq!(started, Some(Hold::Started(session)));

            let second = tokio::spawn(deliver(usage_limit(&hub, SESSION, EXTERNAL)));
            timeout(STEP, deliver(usage_limit(&hub, OTHER, OTHER_EXTERNAL)))
                .await
                .context("another session's hook waited for the blocked one")??;
            assert_eq!(seen.recv().await, Some(Hold::Started(other)));
            assert_eq!(seen.recv().await, Some(Hold::Ended(other)));
            let early = timeout(QUIET, seen.recv()).await;
            assert!(early.is_err(), "the second handler started: {early:?}");
            assert!(!first.is_finished(), "the first hook is still blocked");

            composer.release.add_permits(1);
            timeout(STEP, async {
                first.await??;
                second.await?
            })
            .await
            .context("a released hook never ended")??;
            for expected in [
                Hold::Ended(session),
                Hold::Started(session),
                Hold::Ended(session),
            ] {
                assert_eq!(seen.try_recv().ok(), Some(expected));
            }
            Ok(())
        })
}
