//! A stop answered 200 but left unconsumed when its lease lifetime is lost is dropped (ruling
//! 8e7cc6e9, as Python's `_lifecycle.py:294-301` and `runner.py:386-402` drop it): the next
//! lifetime's startup gate meets no queued stop, no reservation and no exit intent, and no
//! marker is written.

use futures_util::future::BoxFuture;
use tokio::time::timeout;

use super::*;
use crate::lease::{ActiveDaemonLease, NamedLock};
use crate::startup::gate::tests::hub::hub_case;
use crate::startup::gate::{GateError, StartGate};

/// What the stop control read at one gate entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AtGate {
    reserved: bool,
    exit_intent: bool,
}

/// Passes the first lifetime's gate and fails the second's, so the second ends at its gate
/// before any lease work, recording what each entry read.
struct TwoLifetimes {
    control: StopControl,
    entries: Mutex<Vec<AtGate>>,
}

/// The second gate's failure, which ends the second lifetime.
const PROBED: &str = "the second lifetime's gate probed the stop control";

impl StartGate for TwoLifetimes {
    fn run<'a>(&'a self, _: &'a mut ActiveDaemonLease) -> BoxFuture<'a, Result<(), GateError>> {
        Box::pin(async {
            let entered = {
                let mut entries = lock(&self.entries);
                entries.push(AtGate {
                    reserved: self.control.in_progress(),
                    exit_intent: self.control.exit_intent().borrow().is_some(),
                });
                entries.len()
            };
            if entered == 1 {
                Ok(())
            } else {
                Err(GateError::Failed(PROBED.into()))
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_stop_unconsumed_at_the_lease_loss_never_reaches_the_next_gate()
-> anyhow::Result<()> {
    let lines = logs();
    hub_case(async |hub| {
        let mut lease = hub.lease()?;
        anyhow::ensure!(lease.try_acquire().await?, "the case acquires the lease");
        let loss = lease.loss();
        let lease = Arc::new(NamedLock::new(lease));
        let home = tempfile::tempdir()?;
        let supervisor = stop_supervisor(home.path(), &json!({})).without_child();
        let control = supervisor.stop_control();
        let gate = Arc::new(TwoLifetimes {
            control: control.clone(),
            entries: Mutex::new(Vec::new()),
        });
        let mut supervisor = supervisor.with_gate(gate.clone());
        supervisor.lease = Some(lease.clone());
        supervisor.config.heartbeat_interval = Duration::from_millis(100);
        let mut states = supervisor.subscribe();
        let (_shutdown, shutdown) = watch::channel(false);

        let held = async {
            // The childless lifetime is past its gate and heartbeating.
            states
                .wait_for(|state| matches!(state, BackendStatus::Stopped))
                .await?;
            let admitted = control.admitted_under();
            let reservation = control
                .begin_admitted(Instant::now(), admitted)
                .map_err(|error| anyhow::anyhow!("the admitted claim reserves: {error:?}"))?;
            // The row answers 200 here. The loss is published in the same poll, so the
            // supervisor has not received the stop when its lease lifetime is lost.
            let answered = reservation.hand_off(http_restart(false)).is_ok();
            loss.publish();
            anyhow::Ok(answered)
        };
        let (first, answered) = timeout(SPAWN_WAIT, async {
            tokio::join!(supervisor.run(shutdown.clone()), held)
        })
        .await?;
        assert!(answered?, "the claim committed while its lease was live");
        assert_eq!(
            first?,
            SupervisorExit::LeaseLost,
            "the lost lifetime dispatched the stop it had not received before the loss"
        );

        anyhow::ensure!(
            lease.lock_as("test").await.try_acquire().await?,
            "the case reacquires the lease"
        );
        let second = timeout(SPAWN_WAIT, supervisor.run(shutdown)).await?;
        let error = second.expect_err("the second lifetime ends at its gate");
        assert!(
            error.to_string().contains(PROBED),
            "the second lifetime ended before its gate ran: {error:#}"
        );
        assert_eq!(
            *lock(&gate.entries),
            [
                AtGate {
                    reserved: false,
                    exit_intent: false
                },
                AtGate {
                    reserved: false,
                    exit_intent: false
                },
            ],
            "the next lifetime's gate met the dropped stop's reservation or exit intent"
        );
        assert!(
            !control.in_progress(),
            "the dropped stop's reservation is still held"
        );
        assert!(
            lines.phases().is_empty(),
            "the dropped stop was dispatched: {:?}",
            lines.phases()
        );
        assert!(
            !home.path().join(ACTIVE).exists(),
            "the dropped stop wrote its marker"
        );
        Ok(())
    })
    .await
}
