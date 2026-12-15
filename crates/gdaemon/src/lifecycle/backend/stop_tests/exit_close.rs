//! A drained worker that exits inside its wait closes admission at its observed exit, before the
//! group wait, for a committed stop and for a Retire alike.
//!
//! The worker exits on SIGTERM and leaves a same-group member that ignores it, so the group wait
//! always follows the exit. The sample is taken inside the phase line the driver logs when the
//! wait for the leader ends, on the driver's own thread, so no load can move it.

use super::*;
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionWriter};
use crate::lifecycle::backend::{child::leader_has_exited, group_exit::leader_unreaped};
use crate::lifecycle::worker_exchange::Retire;

/// What held when the driver logged that its wait for the leader had ended.
#[derive(Debug, PartialEq, Eq)]
struct AtExit {
    admission_open: bool,
    leader_exited: bool,
    leader_unreaped: bool,
    member_alive: bool,
}

/// Samples [`AtExit`] inside each `worker_terminated` phase line.
struct SampleAtExit {
    home: PathBuf,
    admission: AdmissionHandle,
    samples: Arc<Mutex<Vec<AtExit>>>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SampleAtExit {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut message = Message(String::new());
        event.record(&mut message);
        if message.0 != "stop phase worker_terminated" {
            return;
        }
        let leader = boot_pid(&self.home, 1)
            .and_then(|pid| i32::try_from(pid).ok())
            .expect("spawn 1 recorded its pid");
        let (member, _) = descendants(&self.home, 1).expect("spawn 1 started its descendants");
        lock(&self.samples).push(AtExit {
            admission_open: self.admission.is_open(),
            leader_exited: leader_has_exited(leader),
            leader_unreaped: leader_unreaped(leader).expect("the leader's state is readable"),
            member_alive: alive(member),
        });
    }
}

/// Ends generation 1 through `end` once its admission is open, and returns what held at the
/// worker's observed exit.
async fn at_exit(
    end: impl FnOnce(&StopControl, &tokio::sync::mpsc::UnboundedSender<Retire>),
) -> Vec<AtExit> {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path().to_path_buf();
    let (writer, admission) = AdmissionWriter::new();
    let driver = Arc::try_unwrap(recovery_driver(Vec::new()))
        .ok()
        .expect("fresh recovery driver")
        .with_admission(writer);
    let script = json!({ "periodic_groups": [FREE_A, FREE_B], "descendants": true });
    let mut supervisor = stop_supervisor(&home, &script).with_recovery(Arc::new(driver));
    let control = supervisor.stop_control();
    let retire = supervisor.retire_sender();
    let ops = supervisor.worker_ops();
    let samples = Arc::new(Mutex::new(Vec::new()));
    // The lifetime runs on this thread, so its phase lines reach this thread's subscriber.
    let _guard = tracing::subscriber::set_default(tracing_subscriber::Registry::default().with(
        SampleAtExit {
            home: home.clone(),
            admission: admission.clone(),
            samples: Arc::clone(&samples),
        },
    ));
    let life = Lifetime::new();
    let (exit, opened) = life
        .run(&mut supervisor, async {
            let opened =
                attached(&ops, &home).await && life.wait(ADMIT_WAIT, || admission.is_open()).await;
            if opened {
                end(&control, &retire);
                life.wait(DRAIN_BOUND, || !lock(&samples).is_empty()).await;
            }
            opened
        })
        .await;
    for spawn in [1, 2] {
        if let Some((group, session)) = descendants(&home, spawn) {
            end_process(group);
            end_process(session);
        }
    }
    assert!(opened, "generation 1 attached and opened admission");
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    std::mem::take(&mut *lock(&samples))
}

/// Admission is closed while the exited leader is still unreaped and its group is not empty.
const CLOSED_AT_EXIT: AtExit = AtExit {
    admission_open: false,
    leader_exited: true,
    leader_unreaped: true,
    member_alive: true,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_committed_stop_closes_admission_at_the_worker_s_exit() {
    let samples = at_exit(|control, _| {
        commit(control, http_stop());
    })
    .await;
    assert_eq!(samples, [CLOSED_AT_EXIT]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retire_closes_admission_at_the_worker_s_exit() {
    let samples = at_exit(|_, retire| {
        retire
            .send(Retire { generation: 1 })
            .expect("the supervise loop holds the Retire receiver");
    })
    .await;
    // The lifetime's own signal can end a respawned worker too, so only the Retire's exit counts.
    assert_eq!(samples.first(), Some(&CLOSED_AT_EXIT));
}
