//! Rows for the sweep over bound shared Codex seats, with a stand-in reader.

use std::collections::HashMap;

use gobby_ingress::sessions::seat_search::Seat;
use gobby_terminals::native_seat::ProbeError;

use super::*;
use crate::codex_thread_hosts::{ThreadHost, ThreadHosts};
use crate::session_liveness::codex_shared::{
    CodexConnectionGeneration, CodexThreadSeatLookup, CodexThreadSeatSnapshot, CodexThreadState,
    CodexWorkerEvidence,
    sweep::{Observation, Sweep, ThreadReader, Workers},
};

const WORKER: Seat = Seat {
    pid: 201,
    create_time: 1_800_000_000.0,
};
const TUI_BIRTH: f64 = 1_800_000_001.0;
const FIRST: Uuid = Uuid::from_u128(60);
const SECOND: Uuid = Uuid::from_u128(61);
const FIRST_PANE: Uuid = Uuid::from_u128(62);
const SECOND_PANE: Uuid = Uuid::from_u128(63);
const FIRST_TUI: u32 = 202;
const SECOND_TUI: u32 = 203;
const SEATS: [(Uuid, Uuid, u32); 2] = [
    (FIRST, FIRST_PANE, FIRST_TUI),
    (SECOND, SECOND_PANE, SECOND_TUI),
];

/// What the stand-in provider and process table answer.
struct Scene {
    births: HashMap<u32, f64>,
    unreadable: Vec<u32>,
    reachable: bool,
    connected: bool,
    state: CodexThreadState,
    release_confirmed: bool,
    attached: usize,
    observed: Vec<String>,
    stopped: usize,
}

impl Scene {
    fn current() -> Self {
        Self {
            births: HashMap::from([
                (WORKER.pid, WORKER.create_time),
                (FIRST_TUI, TUI_BIRTH),
                (SECOND_TUI, TUI_BIRTH),
            ]),
            unreadable: Vec::new(),
            reachable: true,
            connected: true,
            state: CodexThreadState::Idle,
            release_confirmed: false,
            attached: 0,
            observed: Vec::new(),
            stopped: 0,
        }
    }
}

type Shared = Arc<Mutex<Scene>>;

struct StandInReader {
    scene: Shared,
    generation: CodexConnectionGeneration,
}

impl ThreadReader for StandInReader {
    fn connected(&self) -> bool {
        self.scene.lock().unwrap().connected
    }

    fn retain(&self, _: &[&str]) {}

    async fn observe(&self, seat: &CodexThreadSeatSnapshot) -> Result<Observation> {
        let mut scene = self.scene.lock().unwrap();
        scene.observed.push(seat.thread_id.clone());
        Ok(Observation {
            lookup: CodexThreadSeatLookup::Bound(Box::new(CodexThreadSeatSnapshot {
                worker: CodexWorkerEvidence::Live {
                    process: WORKER,
                    generation: self.generation,
                },
                state: scene.state.clone(),
                ..seat.clone()
            })),
            release_confirmed: scene.release_confirmed,
        })
    }

    async fn stop(self) {
        self.scene.lock().unwrap().stopped += 1;
    }
}

struct StandInWorkers(Shared);

impl Workers for StandInWorkers {
    type Reader = StandInReader;

    fn birth(&self, pid: u32) -> Result<f64, ProbeError> {
        let scene = self.0.lock().unwrap();
        if scene.unreadable.contains(&pid) {
            return Err(ProbeError::Unreadable);
        }
        scene.births.get(&pid).copied().ok_or(ProbeError::Gone)
    }

    async fn attach(
        &self,
        _: &CodexThreadSeatSnapshot,
        worker: Seat,
    ) -> Result<Option<StandInReader>> {
        let mut scene = self.0.lock().unwrap();
        assert_eq!(worker, WORKER);
        scene.attached += 1;
        Ok(scene.reachable.then(|| StandInReader {
            scene: Arc::clone(&self.0),
            generation: CodexConnectionGeneration(Uuid::new_v4()),
        }))
    }
}

fn sweep(scene: Scene) -> (Shared, Sweep<StandInWorkers>) {
    let scene = Arc::new(Mutex::new(scene));
    let sweep = sweep_over(&scene, Duration::ZERO);
    (scene, sweep)
}

fn sweep_over(scene: &Shared, retry_delay: Duration) -> Sweep<StandInWorkers> {
    Sweep::new(StandInWorkers(Arc::clone(scene)), retry_delay)
}

/// Two paused seats, each in its own pane, on one worker.
async fn bind_seats(fixture: &Fixture) -> Result<()> {
    let machine = MACHINE.to_string();
    let hosts = ThreadHosts::new(&fixture.monitor.pool, &machine);
    for (session, pane, tui) in SEATS {
        fixture
            .session(
                session,
                MACHINE,
                "paused",
                json!({
                    "gobby_terminal_id":pane,
                    "gobby_host_epoch":HOST_EPOCH,
                    "parent_pid":tui,
                    "parent_create_time":TUI_BIRTH,
                }),
            )
            .await?;
        fixture.terminal(pane, session, "live", "gobby").await?;
        let worker = ThreadHost {
            pid: i32::try_from(WORKER.pid)?,
            create_time: WORKER.create_time,
        };
        assert!(hosts.register(&session.to_string(), worker, None).await?);
    }
    Ok(())
}

async fn pane(fixture: &Fixture, id: Uuid) -> Result<(Option<Uuid>, String)> {
    let row = fixture
        .monitor
        .pool
        .get()
        .await?
        .query_one(
            "SELECT session_id, state FROM terminals WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

async fn assert_held(fixture: &Fixture, why: &str) -> Result<()> {
    for (session, terminal, _) in SEATS {
        assert_eq!(fixture.status(session).await?, "paused", "{why}");
        assert_eq!(
            pane(fixture, terminal).await?,
            (Some(session), "live".to_owned()),
            "{why}"
        );
    }
    Ok(())
}

#[test]
fn sweep_ends_only_the_exited_tui_of_a_shared_worker() -> Result<()> {
    with_fixture(async |fixture| {
        bind_seats(&fixture).await?;
        let (scene, mut sweep) = sweep(Scene::current());
        scene.lock().unwrap().births.remove(&FIRST_TUI);

        sweep.run(&fixture.monitor).await?;
        assert_eq!(
            fixture.status(FIRST).await?,
            "expired",
            "the exited TUI ends its own session"
        );
        assert_eq!(pane(&fixture, FIRST_PANE).await?.1, "exited");
        sweep.run(&fixture.monitor).await?;
        assert_eq!(fixture.status(SECOND).await?, "paused");
        assert_eq!(
            pane(&fixture, SECOND_PANE).await?,
            (Some(SECOND), "live".to_owned())
        );
        assert_eq!(*fixture.summaries.0.lock().unwrap(), [FIRST]);
        Ok(())
    })
}

#[test]
fn sweep_ends_an_exited_tui_without_its_worker() -> Result<()> {
    with_fixture(async |fixture| {
        bind_seats(&fixture).await?;
        let (scene, mut sweep) = sweep(Scene::current());
        {
            let mut scene = scene.lock().unwrap();
            scene.births.remove(&WORKER.pid);
            scene.births.remove(&FIRST_TUI);
        }
        sweep.run(&fixture.monitor).await?;
        assert_eq!(
            fixture.status(FIRST).await?,
            "expired",
            "an exited TUI needs no provider evidence"
        );
        assert_eq!(fixture.status(SECOND).await?, "paused");
        assert_eq!(scene.lock().unwrap().attached, 0);
        Ok(())
    })
}

#[test]
fn sweep_shares_one_reader_and_retires_it_with_the_worker() -> Result<()> {
    with_fixture(async |fixture| {
        bind_seats(&fixture).await?;
        let (scene, mut sweep) = sweep(Scene::current());
        sweep.run(&fixture.monitor).await?;
        sweep.run(&fixture.monitor).await?;
        {
            let mut scene = scene.lock().unwrap();
            assert_eq!(scene.attached, 1, "sibling seats share one reader");
            assert_eq!(scene.observed.len(), 4, "every pass reads both threads");
            assert_eq!(scene.stopped, 0);
            scene.births.remove(&WORKER.pid);
        }
        sweep.run(&fixture.monitor).await?;
        assert_eq!(
            scene.lock().unwrap().stopped,
            1,
            "a dead worker's reader is stopped"
        );
        assert_held(&fixture, "a dead worker leaves live TUIs alone").await?;

        scene
            .lock()
            .unwrap()
            .births
            .insert(WORKER.pid, WORKER.create_time);
        sweep.run(&fixture.monitor).await?;
        sweep.stop().await;
        let scene = scene.lock().unwrap();
        assert_eq!(scene.attached, 2);
        assert_eq!(scene.stopped, 2, "stopping the sweep stops its readers");
        Ok(())
    })
}

#[test]
fn sweep_holds_live_seats_through_unknown_evidence() -> Result<()> {
    with_fixture(async |fixture| {
        bind_seats(&fixture).await?;
        let (scene, mut sweep) = sweep(Scene {
            reachable: false,
            ..Scene::current()
        });
        sweep_over(&scene, Duration::from_secs(3600))
            .run(&fixture.monitor)
            .await?;
        assert_eq!(
            scene.lock().unwrap().attached,
            1,
            "one failed attachment is paced across sibling seats"
        );
        assert_held(&fixture, "an unreachable worker proves nothing").await?;

        {
            let mut scene = scene.lock().unwrap();
            scene.reachable = true;
            scene.release_confirmed = true;
            scene.unreadable = vec![FIRST_TUI, SECOND_TUI];
            scene.state = CodexThreadState::NotLoaded;
        }
        sweep.run(&fixture.monitor).await?;
        assert_held(&fixture, "an unreadable TUI is not a dead TUI").await?;

        {
            let mut scene = scene.lock().unwrap();
            scene.unreadable.clear();
            scene.state = CodexThreadState::SystemError;
        }
        sweep.run(&fixture.monitor).await?;
        assert_held(&fixture, "a provider error is not an unload").await
    })
}

#[test]
fn sweep_releases_a_pane_only_after_a_confirmed_unload() -> Result<()> {
    with_fixture(async |fixture| {
        bind_seats(&fixture).await?;
        let (scene, mut sweep) = sweep(Scene {
            state: CodexThreadState::NotLoaded,
            ..Scene::current()
        });
        sweep.run(&fixture.monitor).await?;
        assert_eq!(
            scene.lock().unwrap().observed.len(),
            2,
            "both threads were read"
        );
        assert_held(&fixture, "a bare not-loaded read releases nothing").await?;

        scene.lock().unwrap().release_confirmed = true;
        sweep.run(&fixture.monitor).await?;
        for (session, terminal, _) in SEATS {
            assert_eq!(
                pane(&fixture, terminal).await?,
                (None, "live".to_owned()),
                "a confirmed unload frees the pane"
            );
            assert_eq!(fixture.status(session).await?, "paused");
        }
        Ok(())
    })
}
