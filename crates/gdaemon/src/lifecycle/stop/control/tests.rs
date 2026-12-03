use super::*;
use std::sync::Barrier;
use std::time::Duration;

fn restart() -> StopRequest {
    StopRequest {
        intent: StopIntent::Restart,
        drain_terminals: false,
        source: "http_restart",
        marker: Some(MarkerSpec {
            source: "http_restart",
            intent: MarkerIntent::Restart,
            details: Map::new(),
        }),
    }
}

fn reserve(control: &StopControl) -> StopReservation {
    match control.begin(Instant::now()) {
        Ok(reservation) => reservation,
        Err(error) => panic!("an idle control reserves the stop, got {error:?}"),
    }
}

#[test]
fn begin_is_one_compare_exchange_and_loser_gets_busy() {
    let (control, _requests) = StopControl::new();
    let contenders = 8;
    let start = Arc::new(Barrier::new(contenders));
    let outcomes: Vec<_> = (0..contenders)
        .map(|_| {
            let control = control.clone();
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                // Each winner keeps its reservation, so a loser cannot win after a release.
                control.begin(Instant::now()).map(std::mem::forget)
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|thread| thread.join().expect("the contender thread finishes"))
        .collect();
    let won = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
    assert_eq!(
        won, 1,
        "exactly one contender reserves the stop: {outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .filter_map(|outcome| outcome.err())
            .all(|error| error == BeginError::StopBusy),
        "every loser gets StopBusy: {outcomes:?}"
    );
    assert!(control.in_progress());
}

#[test]
fn begin_publishes_nothing_until_hand_off() {
    let (control, mut requests) = StopControl::new();
    let exit_intent = control.exit_intent();
    let reservation = reserve(&control);
    assert!(control.in_progress(), "the reservation starts the stop");
    assert!(
        exit_intent.borrow().is_none(),
        "exit_intent stays None while the reservation is held"
    );
    assert!(
        requests.try_recv().is_none(),
        "nothing reaches the supervisor"
    );
    std::mem::forget(reservation);
}

#[test]
fn hand_off_commits_synchronously_and_publishes_exit_intent() {
    let (control, mut requests) = StopControl::new();
    let exit_intent = control.exit_intent();
    let t0 = Instant::now();
    let reservation = control
        .begin(t0)
        .expect("an idle control reserves the stop");
    assert!(
        reservation.hand_off(restart()).is_ok(),
        "a live supervisor takes the stop"
    );
    let published = *exit_intent.borrow();
    assert_eq!(
        published.map(|budget| budget.t0),
        Some(t0),
        "exit_intent carries the stop's budget once hand_off returns"
    );
    let committed = requests
        .try_recv()
        .expect("the committed stop is already queued when hand_off returns");
    assert_eq!(committed.request, restart());
    assert_eq!(committed.budget.t0, t0);
    assert!(control.in_progress(), "a committed stop stays in progress");
}

#[test]
fn each_commit_takes_the_next_stop_id() {
    let (control, mut requests) = StopControl::new();
    let mut ids = Vec::new();
    for _ in 0..2 {
        assert!(reserve(&control).hand_off(restart()).is_ok());
        ids.push(requests.try_recv().expect("the stop is queued").stop_id);
        requests.finish_generation();
    }
    assert_eq!(ids.len(), 2);
    assert!(
        ids[1] > ids[0],
        "each committed stop gets a new id: {ids:?}"
    );
}

#[test]
fn hand_off_to_dropped_receiver_returns_reservation_and_release_resets_started() {
    let (control, requests) = StopControl::new();
    drop(requests);
    let reservation = reserve(&control);
    let Err((error, returned)) = reservation.hand_off(restart()) else {
        panic!("a vanished supervisor cannot take the stop");
    };
    assert_eq!(error, BeginError::StopUnavailable);
    assert!(
        control.in_progress(),
        "the returned reservation still holds the stop"
    );
    drop(returned);
    assert!(!control.in_progress(), "dropping it releases the stop");
    assert!(
        control.exit_intent().borrow().is_none(),
        "nothing was published"
    );
}

#[test]
fn dropped_reservation_writes_and_removes_nothing() {
    let home = tempfile::tempdir().expect("a temporary home");
    let marker = home.path().join("shutdown_intent_active.json");
    let cli = br#"{"source":"cli","intent":"restart","timestamp":1.0}"#;
    std::fs::write(&marker, cli).expect("the CLI marker is written");
    let (control, _requests) = StopControl::new();
    drop(reserve(&control));
    assert_eq!(
        std::fs::read(&marker).expect("the CLI marker is still there"),
        cli,
        "the CLI marker is byte-identical"
    );
    let names: Vec<_> = std::fs::read_dir(home.path())
        .expect("the home lists")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(
        names,
        ["shutdown_intent_active.json"],
        "no file was created"
    );
}

#[test]
fn dropped_reservation_releases() {
    let (control, _requests) = StopControl::new();
    drop(reserve(&control));
    assert!(
        !control.in_progress(),
        "the dropped reservation released the stop"
    );
    assert!(
        control.begin(Instant::now()).is_ok(),
        "a later stop reserves again"
    );
}

#[test]
fn begin_sets_the_attached_flag() {
    let (control, _requests) = StopControl::new();
    let flag = StopFlag::new();
    control.attach(flag.clone());
    assert!(
        !flag.is_set(),
        "attaching outside a stop leaves the flag unset"
    );
    let reservation = reserve(&control);
    assert!(flag.is_set(), "begin sets the attached generation's flag");
    std::mem::forget(reservation);
}

#[test]
fn attach_during_a_reservation_sets_the_new_flag() {
    let (control, _requests) = StopControl::new();
    let reservation = reserve(&control);
    let late = StopFlag::new();
    control.attach(late.clone());
    assert!(
        late.is_set(),
        "a generation attached after begin is fenced at once"
    );
    std::mem::forget(reservation);
}

#[test]
fn unhanded_release_clears_the_registered_flag() {
    let (control, _requests) = StopControl::new();
    let flag = StopFlag::new();
    control.attach(flag.clone());
    drop(reserve(&control));
    assert!(
        !flag.is_set(),
        "the live generation serves again after an unhanded release"
    );
}

#[test]
fn generation_attached_in_the_window_is_cleared_by_the_release() {
    let (control, _requests) = StopControl::new();
    let reservation = reserve(&control);
    let late = StopFlag::new();
    control.attach(late.clone());
    drop(reservation);
    assert!(
        !late.is_set(),
        "a generation attached inside the window serves after the release"
    );
}

#[test]
fn committed_predecessor_stays_fenced_after_finish_generation() {
    let (control, mut requests) = StopControl::new();
    let old = StopFlag::new();
    control.attach(old.clone());
    assert!(reserve(&control).hand_off(restart()).is_ok());
    let _committed = requests.try_recv().expect("the stop is queued");
    requests.finish_generation();
    assert!(old.is_set(), "the stopped generation's flag stays set");
    let fresh = StopFlag::new();
    control.attach(fresh.clone());
    assert!(!fresh.is_set(), "the respawned generation's flag is unset");
}

#[test]
fn finish_generation_clears_started_and_exit_intent_and_drains_requests() {
    let (control, mut requests) = StopControl::new();
    let old = StopFlag::new();
    control.attach(old.clone());
    assert!(reserve(&control).hand_off(restart()).is_ok());
    assert!(control.exit_intent().borrow().is_some());
    // The committed stop is left in the queue: it is the stale request finish drops.
    requests.finish_generation();
    assert!(!control.in_progress(), "admission reopens");
    assert!(
        control.exit_intent().borrow().is_none(),
        "exit_intent reads None"
    );
    assert!(
        requests.try_recv().is_none(),
        "the stale request was dropped"
    );
    assert!(old.is_set(), "the old generation's flag stays set");
    assert!(
        reserve(&control).hand_off(restart()).is_ok(),
        "a fresh stop reserves and commits"
    );
}

#[tokio::test]
async fn a_committed_stop_wakes_the_supervisor() {
    let (control, mut requests) = StopControl::new();
    let waiter = tokio::spawn(async move { requests.recv().await.map(|stop| stop.request) });
    tokio::task::yield_now().await;
    assert!(reserve(&control).hand_off(restart()).is_ok());
    let received = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the supervisor wakes")
        .expect("the waiter finishes");
    assert_eq!(received, Some(restart()));
}

#[tokio::test(start_paused = true)]
async fn retire_retry_sees_a_release_before_its_first_poll() {
    let (control, _requests) = StopControl::new();
    let held = reserve(&control);
    let mut started = control.started();
    assert!(*started.borrow(), "the watch reads the held reservation");
    // The release lands on another thread after the loser's StopBusy and before its first poll.
    assert_eq!(
        control.begin(Instant::now()).err(),
        Some(BeginError::StopBusy)
    );
    std::thread::spawn(move || drop(held))
        .join()
        .expect("the releasing thread finishes");
    let released = tokio::time::timeout(Duration::ZERO, started.wait_for(|started| !started))
        .await
        .expect("a release before the first poll is seen without a wake")
        .is_ok();
    assert!(released, "the control is still alive");
    assert!(control.begin(Instant::now()).is_ok(), "the retry reserves");
}

#[test]
fn next_stop_against_finish_generation_is_fully_committed() {
    // Stop A is committed and received; its restart's finish_generation races stop B, which
    // retries begin until the release and then hands off at once. B's commit lands in any
    // window finish_generation leaves open, so B must end queued, published and in progress:
    // finish_generation never clears a stop committed after it.
    for round in 0..200 {
        let (control, mut requests) = StopControl::new();
        assert!(
            reserve(&control).hand_off(restart()).is_ok(),
            "stop A commits"
        );
        let _a = requests.try_recv().expect("stop A is received");
        let start = Arc::new(Barrier::new(2));
        let next = {
            let control = control.clone();
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                loop {
                    match control.begin(Instant::now()) {
                        Ok(reservation) => {
                            break reservation.hand_off(restart()).map_err(|(error, _)| error);
                        }
                        Err(BeginError::StopBusy) => std::hint::spin_loop(),
                        Err(error) => break Err(error),
                    }
                }
            })
        };
        start.wait();
        requests.finish_generation();
        match next.join().expect("stop B's thread finishes") {
            Err(error) => panic!("round {round}: stop B commits after the release, got {error:?}"),
            Ok(()) => {
                assert!(
                    requests.try_recv().is_some(),
                    "round {round}: stop B is queued"
                );
                assert!(
                    control.exit_intent().borrow().is_some(),
                    "round {round}: stop B's budget is published"
                );
                assert!(
                    control.in_progress(),
                    "round {round}: stop B holds the reservation"
                );
            }
        }
    }
}

#[test]
fn hand_off_and_finish_generation_serialize() {
    // A held reservation's commit races a finish_generation. Either the commit lands first and
    // the finish clears it (nothing queued, exit_intent None), or the finish lands first and the
    // commit stands (queued, exit_intent Some). Never one without the other.
    for round in 0..500 {
        let (control, mut requests) = StopControl::new();
        let reservation = reserve(&control);
        let start = Arc::new(Barrier::new(2));
        let commit = {
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                reservation.hand_off(restart()).is_ok()
            })
        };
        start.wait();
        requests.finish_generation();
        assert!(
            commit.join().expect("the committing thread finishes"),
            "round {round}: the commit reaches the live receiver"
        );
        let queued = requests.try_recv().is_some();
        let published = control.exit_intent().borrow().is_some();
        assert_eq!(
            queued, published,
            "round {round}: a queued stop and a published exit_intent go together"
        );
    }
}

/// Review finding 3, round 2: the generation an admitted claim entered under is replaced
/// between its reservation and its commit. The commit is refused, and the replacement's flag
/// is never set, not even while the doomed reservation is held.
#[test]
fn admitted_commit_refused_once_its_generation_is_replaced_before_publication() {
    let (control, mut requests) = StopControl::new();
    let first = StopFlag::new();
    control.attach(first.clone());
    let admitted = control.admitted_under();
    let reservation = control
        .begin_admitted(Instant::now(), admitted)
        .expect("a current admission reserves the stop");
    assert!(
        first.is_set(),
        "the reservation fences the admitted generation"
    );

    let replacement = StopFlag::new();
    control.attach(replacement.clone());
    assert!(
        !replacement.is_set(),
        "a reservation the attach superseded fenced the replacement generation"
    );
    let Err((error, returned)) = reservation.hand_off(restart()) else {
        panic!("a reservation whose generation was replaced committed its stop");
    };
    assert_eq!(error, BeginError::Superseded);
    drop(returned);
    assert!(requests.try_recv().is_none(), "nothing was queued");
    assert!(control.exit_intent().borrow().is_none());
    assert!(!control.in_progress());
    assert!(!replacement.is_set(), "the replacement stays unfenced");

    // A claim under the replacement still commits, and fences it.
    let admitted = control.admitted_under();
    let reservation = control
        .begin_admitted(Instant::now(), admitted)
        .expect("the replacement's admission reserves the stop");
    assert!(reservation.hand_off(restart()).is_ok());
    assert!(replacement.is_set());
    assert!(requests.try_recv().is_some());
}

/// Review finding 3, round 2: an admission retired between an admitted reservation and its
/// commit (a generation taken for a stop, a lifetime's end) refuses the commit.
#[test]
fn admitted_commit_refused_once_its_admission_is_retired_before_publication() {
    let (control, mut requests) = StopControl::new();
    let flag = StopFlag::new();
    control.attach(flag.clone());
    let admitted = control.admitted_under();
    let reservation = control
        .begin_admitted(Instant::now(), admitted)
        .expect("a current admission reserves the stop");
    control.retire_admission();
    let Err((error, returned)) = reservation.hand_off(restart()) else {
        panic!("a reservation whose admission was retired committed its stop");
    };
    assert_eq!(error, BeginError::Superseded);
    drop(returned);
    assert!(requests.try_recv().is_none());
    assert!(!control.in_progress());
    assert!(
        !flag.is_set(),
        "the released reservation lifts its own fence"
    );
}

fn commit_admitted(control: &StopControl) {
    let reservation = control
        .begin_admitted(Instant::now(), control.admitted_under())
        .expect("a current admission reserves the stop");
    assert!(reservation.hand_off(restart()).is_ok());
}

fn assert_settled(control: &StopControl, requests: &mut StopRequests, why: &str) {
    assert!(
        requests.try_recv().is_none(),
        "{why}: the stale stop was dispatched"
    );
    assert!(
        !control.in_progress(),
        "{why}: the reservation was not settled"
    );
    assert!(
        control.exit_intent().borrow().is_none(),
        "{why}: exit_intent still reads a budget"
    );
}

/// Review finding 3, round 2: an admitted commit after its lifetime's lease is published lost
/// is refused, and a stop committed before the loss is not dispatched after it.
#[test]
fn a_lost_lease_refuses_the_commit_and_drops_the_queued_stop() {
    let (lease, watch) = watch::channel(LeaseState::Active);
    let (control, mut requests) = StopControl::new();
    control.bind_lease(watch);
    let admitted = control.admitted_under();
    lease.send_replace(LeaseState::Lost);
    assert!(matches!(
        control.begin_admitted(Instant::now(), admitted),
        Err(BeginError::Superseded)
    ));

    let (lease, watch) = watch::channel(LeaseState::Active);
    control.bind_lease(watch);
    commit_admitted(&control);
    lease.send_replace(LeaseState::Lost);
    assert_settled(&control, &mut requests, "lost lease");
}

/// A reacquired lease republishes Active; a stop committed under the earlier authority is
/// still not dispatched.
#[test]
fn a_reacquired_lease_does_not_revive_a_stop_of_the_earlier_authority() {
    let (lease, watch) = watch::channel(LeaseState::Active);
    let (control, mut requests) = StopControl::new();
    control.bind_lease(watch);
    commit_admitted(&control);
    lease.send_replace(LeaseState::Lost);
    lease.send_replace(LeaseState::Active);
    assert_settled(&control, &mut requests, "reacquired lease");
}

/// The lifetime's end drops an admitted stop it left queued and settles its reservation, so
/// the next lifetime's first attach is not fenced. A queued signal stop survives the end.
#[test]
fn lifetime_end_settles_a_queued_admitted_stop_and_keeps_a_signal_stop() {
    let (_lease, watch) = watch::channel(LeaseState::Active);
    let (control, mut requests) = StopControl::new();
    control.bind_lease(watch);
    commit_admitted(&control);
    requests.end_lifetime();
    let next = StopFlag::new();
    control.attach(next.clone());
    assert!(!next.is_set(), "the next lifetime's generation was fenced");
    assert_settled(&control, &mut requests, "lifetime end");

    control.commit_signal(Instant::now());
    requests.end_lifetime();
    let signal = requests
        .try_recv()
        .expect("the signal stop outlives the lifetime");
    assert_eq!(signal.request.source, "signal");
    assert!(control.in_progress());
}

/// The intended boundary inside one lifetime: an admitted stop committed while no worker is
/// attached (a crash backoff) is still dispatched after the next generation attaches, and that
/// attach fences the generation before its first frame. Only a lifetime's end drops it.
#[test]
fn a_childless_admitted_stop_reaches_the_next_generation_fenced() {
    let (_lease, watch) = watch::channel(LeaseState::Active);
    let (control, mut requests) = StopControl::new();
    control.bind_lease(watch);
    commit_admitted(&control);
    let next = StopFlag::new();
    control.attach(next.clone());
    assert!(
        next.is_set(),
        "the generation attached after the commit is fenced"
    );
    assert!(
        requests.try_recv().is_some(),
        "a stop committed in the same lifetime is dispatched"
    );
}
