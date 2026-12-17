//! Red 4a: the worker adapter for Python's two spawn owner sets maps every failure,
//! named by `OpError` variant, to the uncertain answer (ruling S9 items 2, 4, 5 and 7).

use std::{sync::Arc, time::Duration};

use futures_util::FutureExt;
use gobby_agents::spawn_occupancy::{SpawnClaim, SpawnOccupancy, SpawnResource};
use gobby_terminals::SpawnOwners;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use uuid::Uuid;

use crate::lifecycle::worker_exchange::{ExchangeDriver, QUEUE_DEPTH};
use crate::lifecycle::worker_handshake::WorkerSession;
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker, Rig};
use crate::lifecycle::worker_ops::{OpError, StopFlag, WorkerOpClient, WorkerOps};

use super::owners::CoexistingOwners;

const PANE: &str = "a3110000-0000-4000-8000-0000000000b1";
const OTHER_PANE: &str = "a3110000-0000-4000-8000-0000000000b2";
const TERMINAL: &str = "a3110000-0000-4000-8000-0000000000b3";
const STRANGER: &str = "a3110000-0000-4000-8000-0000000000bf";
const SENTINEL: &str = "private-worker-text-4a";

/// The map's bound on each owner call (`docs/port/map-v2.md:982`).
const PER_CALL: Duration = Duration::from_secs(2);
const FAR: Duration = Duration::from_secs(100);

#[tokio::test(start_paused = true)]
async fn coexistence_probes_preserve_reservations_from_both_owners() -> anyhow::Result<()> {
    let rig = rig([Answer::Reply(json!([PANE])), Answer::Reply(json!([]))]);
    let native = Arc::new(SpawnOccupancy::default());
    let attempt_id = Uuid::from_u128(27);
    native.initialize(&[
        SpawnClaim {
            resource: SpawnResource::WorkspacePane(uuid(OTHER_PANE)),
            attempt_id,
        },
        SpawnClaim {
            resource: SpawnResource::Terminal(uuid(TERMINAL)),
            attempt_id,
        },
    ])?;
    let owners = CoexistingOwners {
        python: attached(&rig),
        _native: native,
    };
    let mut panes = owners
        .workspace_spawns_in_flight(&[uuid(PANE), uuid(OTHER_PANE)])
        .await
        .expect("both pane owner sets are available");
    panes.sort_unstable();
    assert_eq!(panes, [uuid(PANE), uuid(OTHER_PANE)]);
    assert_eq!(
        owners
            .terminal_spawns_in_doubt(&[uuid(TERMINAL)])
            .await
            .expect("both terminal owner sets are available"),
        [uuid(TERMINAL)]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn coexistence_probe_cannot_treat_uninitialized_native_owner_as_empty() {
    let rig = rig([Answer::Reply(json!([]))]);
    let owners = CoexistingOwners {
        python: attached(&rig),
        _native: Arc::new(SpawnOccupancy::default()),
    };
    assert!(
        owners
            .workspace_spawns_in_flight(&[uuid(PANE)])
            .await
            .is_err()
    );
}

#[derive(Debug, Clone, Copy)]
enum Set {
    Panes,
    Terminals,
}

/// Asks one owner set through the worker; `None` is the uncertain answer.
async fn probe(ops: &WorkerOps<FakeWorker>, set: Set, ids: &[Uuid]) -> Option<Vec<Uuid>> {
    match set {
        Set::Panes => ops.workspace_spawns_in_flight(ids).await,
        Set::Terminals => ops.terminal_spawns_in_doubt(ids).await,
    }
    .ok()
}

fn uuid(id: &str) -> Uuid {
    id.parse().unwrap()
}

/// Use the exchange's production read-only registration for workspace probes.
fn rig(answers: impl IntoIterator<Item = Answer>) -> Rig {
    let worker = FakeWorker::answering(answers);
    let (retire, retires) = mpsc::unbounded_channel();
    let session = WorkerSession::new(1).expect("the generation is nonzero");
    let (driver, client) = ExchangeDriver::spawn(worker.clone(), session, retire.clone());
    let stop = StopFlag::new();
    let ops = WorkerOpClient::new(client, driver.generation(), stop.clone(), retire);
    Rig {
        worker,
        driver,
        ops,
        stop,
        retires,
    }
}

fn attached(rig: &Rig) -> WorkerOps<FakeWorker> {
    WorkerOps::new(watch::channel(Some(rig.ops.clone())).1)
}

async fn turns_until(ready: impl Fn() -> bool) -> bool {
    for _ in 0..1000 {
        if ready() {
            return true;
        }
        tokio::task::yield_now().await;
    }
    ready()
}

#[tokio::test(start_paused = true)]
async fn owner_probe_reads_the_named_subset() {
    let rig = rig([
        Answer::Reply(json!([PANE])),
        Answer::Reply(json!([TERMINAL])),
    ]);
    let ops = attached(&rig);
    let panes = probe(&ops, Set::Panes, &[uuid(PANE), uuid(OTHER_PANE)]).await;
    let terminals = probe(&ops, Set::Terminals, &[uuid(TERMINAL)]).await;
    assert_eq!(panes, Some(vec![uuid(PANE)]));
    assert_eq!(terminals, Some(vec![uuid(TERMINAL)]));
    assert_eq!(
        rig.worker.frames(),
        vec![
            (
                "workspace_spawns_in_flight".to_owned(),
                json!({"pane_ids": [PANE, OTHER_PANE]}),
            ),
            (
                "terminal_spawns_in_doubt".to_owned(),
                json!({"terminal_ids": [TERMINAL]}),
            ),
        ],
    );
}

#[tokio::test(start_paused = true)]
async fn owner_probe_fails_closed_on_every_op_error() {
    // NotServing: no worker attached, and a worker that is not ready.
    let detached = WorkerOps::new(watch::channel(None).1);
    assert_eq!(
        probe(&detached, Set::Panes, &[uuid(PANE)]).await,
        None,
        "NotServing"
    );

    // NotServing, UnknownCommand and OpFailed from the worker's error envelopes.
    for (code, message, variant) in [
        ("not_ready", "worker is not ready", "NotServing"),
        ("unknown_command", "unknown command", "UnknownCommand"),
        ("op_failed", SENTINEL, "OpFailed"),
    ] {
        for set in [Set::Panes, Set::Terminals] {
            let rig = rig([Answer::Error(code, message)]);
            let answer = probe(&attached(&rig), set, &[uuid(PANE)]).await;
            assert_eq!(answer, None, "{variant} on {set:?}");
        }
    }

    // Deadline: a written probe unanswered within the per-call bound.
    for set in [Set::Panes, Set::Terminals] {
        let rig = rig([Answer::Wedged]);
        let started = Instant::now();
        let answer = probe(&attached(&rig), set, &[uuid(PANE)]).await;
        assert_eq!(answer, None, "Deadline on {set:?}");
        assert_eq!(started.elapsed(), PER_CALL, "Deadline on {set:?}");
    }

    // Channel: the exchange is closed.
    let closed = rig([]);
    let ops = attached(&closed);
    closed.driver.drain().await;
    assert_eq!(
        probe(&ops, Set::Terminals, &[uuid(TERMINAL)]).await,
        None,
        "Channel"
    );
    assert!(closed.worker.ops().is_empty(), "Channel writes no frame");
}

#[tokio::test(start_paused = true)]
async fn owner_probe_timeout_keeps_worker_attached() {
    for (set, name) in [
        (Set::Panes, "workspace_spawns_in_flight"),
        (Set::Terminals, "terminal_spawns_in_doubt"),
    ] {
        let mut rig = rig([Answer::Held(json!([])), Answer::Reply(json!("ready"))]);
        let started = Instant::now();
        assert_eq!(probe(&attached(&rig), set, &[uuid(PANE)]).await, None);
        assert_eq!(started.elapsed(), PER_CALL, "{name} caller deadline");
        assert_eq!(rig.worker.ops(), vec![name], "{name} wrote a frame");
        assert_eq!(
            rig.retires.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "{name} timeout must retain the worker generation"
        );

        rig.worker.release();
        assert_eq!(
            rig.ops
                .invoke("probe.next", json!({}), Instant::now() + FAR)
                .await,
            Ok(json!("ready")),
            "{name} leaves the same worker available"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn owner_probe_busy_at_enqueue_is_unwritten_and_uncertain() {
    let busy = rig([Answer::Held(json!("first"))]);
    let filler = busy.ops.clone();
    let first = tokio::spawn(async move {
        filler
            .invoke("probe.first", json!({}), Instant::now() + FAR)
            .await
    });
    assert!(
        turns_until(|| busy.worker.ops().len() == 1).await,
        "the first call is in flight"
    );
    let queued: Vec<_> = (0..QUEUE_DEPTH)
        .map(|_| {
            let filler = busy.ops.clone();
            tokio::spawn(async move {
                filler
                    .invoke("probe.queued", json!({}), Instant::now() + FAR)
                    .await
            })
        })
        .collect();
    for _ in 0..1000 {
        tokio::task::yield_now().await;
    }
    assert!(
        queued.iter().all(|call| !call.is_finished()),
        "every filler call is admitted to the queue"
    );
    // Saturation: an admitted call stays pending on its first poll, while the exchange
    // refuses a call at a full queue as Busy before any await.
    assert_eq!(
        busy.ops
            .invoke("probe.saturated", json!({}), Instant::now() + FAR)
            .now_or_never(),
        Some(Err(OpError::Unwritten)),
        "the queue is full"
    );
    for set in [Set::Panes, Set::Terminals] {
        let started = Instant::now();
        let answer = probe(&attached(&busy), set, &[uuid(PANE)]).await;
        assert_eq!(answer, None, "Unwritten (Busy at enqueue) on {set:?}");
        // A probe admitted to the queue would wait out its deadline on the paused clock.
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "Busy at enqueue answers at once on {set:?}"
        );
    }
    assert_eq!(
        busy.worker.ops(),
        vec!["probe.first".to_owned()],
        "a refused probe reaches no worker"
    );
    busy.worker.release();
    let _ = first.await;
    for call in queued {
        call.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn owner_probe_fails_closed_on_a_bad_reply() {
    let bad: [(&str, Value); 5] = [
        ("stranger", json!([PANE, STRANGER])),
        ("not an array", json!({"pane_ids": [PANE]})),
        ("null", Value::Null),
        ("not a uuid", json!(["pane-one"])),
        ("not a string", json!([7])),
    ];
    for (case, reply) in bad {
        for set in [Set::Panes, Set::Terminals] {
            let rig = rig([Answer::Reply(reply.clone())]);
            let answer = probe(&attached(&rig), set, &[uuid(PANE), uuid(OTHER_PANE)]).await;
            assert_eq!(answer, None, "{case} on {set:?}");
        }
    }
}
