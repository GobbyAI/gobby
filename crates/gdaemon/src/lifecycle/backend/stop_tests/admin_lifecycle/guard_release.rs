//! Release behavior through the native stop handler without a daemon lease.

use super::*;
use crate::admin_lifecycle::ports::HeldLease;
use crate::admin_lifecycle::tests::support::context;
use crate::front_door::proxy::client_for;
use crate::startup::StartForm;

struct ReleaseSpy {
    attempts: Arc<Mutex<Vec<(Instant, Instant)>>>,
    stalls: bool,
}

impl HeldLease for ReleaseSpy {
    fn release(
        self: Box<Self>,
        deadline: Instant,
    ) -> BoxFuture<'static, Result<(), PortUnavailable>> {
        Box::pin(async move {
            self.attempts
                .lock()
                .unwrap()
                .push((Instant::now(), deadline));
            if self.stalls {
                std::future::pending().await
            } else {
                Ok(())
            }
        })
    }
}

impl HandoffGuardPort for ReleaseSpy {
    fn try_guard(&self, _machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        Box::pin(async {
            Ok(HandoffGuard::new(Box::new(Self {
                attempts: self.attempts.clone(),
                stalls: self.stalls,
            })))
        })
    }
}

async fn stop_with_guard_spy(stalls: bool) {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let AdminRun {
        home,
        mut supervisor,
        admission,
        door,
        life,
        ..
    } = AdminRun::new(|ports| {
        ports.handoff = Arc::new(ReleaseSpy {
            attempts: attempts.clone(),
            stalls,
        });
    });
    let status = supervisor.subscribe();
    let ops = supervisor.worker_ops();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            if let Err(state) =
                serving_generation(&life, home.path(), 1, &status, &admission, &ops, None).await
            {
                return Err(format!("generation 1 did not open {state}"));
            }
            let response = send(&door, SHUTDOWN_PATH).await;
            if response.status() != StatusCode::OK {
                return Err(format!("shutdown replied {}", response.status()));
            }
            if !life.wait(SPAWN_WAIT, || life.exited()).await {
                return Err("plain stop did not finish its guarded teardown".to_owned());
            }
            Ok(())
        })
        .await;
    assert_eq!(observed, Ok(()));
    assert_eq!(exit.unwrap(), SupervisorExit::Stopped);
    let attempts = attempts.lock().unwrap();
    let [(entered, deadline)] = attempts.as_slice() else {
        panic!("expected one guard release even without a daemon lease, got {attempts:?}");
    };
    let offered = deadline.saturating_duration_since(*entered);
    assert!(!offered.is_zero() && offered <= Duration::from_millis(250));
    if stalls {
        assert!(Instant::now() - *entered < Duration::from_millis(500));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_releases_handoff_guard_with_no_daemon_lease() {
    stop_with_guard_spy(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_handoff_guard_release_has_a_250ms_bound() {
    stop_with_guard_spy(true).await;
}

#[tokio::test]
async fn childless_stop_releases_handoff_guard() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let home = tempfile::tempdir().expect("test home");
    let mut supervisor = stop_supervisor(home.path(), &json!({})).without_child();
    let mut bindings = ports(Arc::new(Script::default()), supervisor.stop_control());
    bindings.handoff = Arc::new(ReleaseSpy {
        attempts: attempts.clone(),
        stalls: false,
    });
    let mut front_state = state(
        peer(),
        context(home.path(), RunnerMode::Rust, Some(bindings)),
    );
    front_state.client = client_for(StartForm::NoWorker);
    let door = native_door(front_state, FAMILIES);
    let life = Lifetime::new();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            let reply = send(&door, SHUTDOWN_PATH).await;
            if reply.status() != StatusCode::OK {
                return Err(format!("childless shutdown replied {}", reply.status()));
            }
            if !life.wait(SPAWN_WAIT, || life.exited()).await {
                return Err("childless shutdown did not end the lifetime".to_owned());
            }
            Ok(())
        })
        .await;
    assert_eq!(observed, Ok(()));
    assert_eq!(exit.unwrap(), SupervisorExit::Stopped);
    assert!(boots(home.path()).is_empty());
    assert_eq!(
        attempts.lock().unwrap().len(),
        1,
        "childless stop must release its guard once"
    );
}
