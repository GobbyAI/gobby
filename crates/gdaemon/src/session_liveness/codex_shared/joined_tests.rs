//! Join the real P3 window binding to controlled process and passive-read evidence.

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use gobby_ingress::sessions::cli_claim::create_time_matches;

use super::{
    BOUND, CLI, CLI_START, EPOCH, HOST_PID, MACHINE, SESSION, Scene, Seat, TERMINAL, Uuid,
    with_scene,
};
use crate::codex_thread_hosts::{ThreadHost, ThreadHosts};
use crate::codex_window_code::HostWindows;
use crate::session_liveness::codex_shared::{
    CodexConnectionGeneration, CodexThreadSeatLookup, CodexThreadSeatRead, CodexThreadState,
    CodexWorkerEvidence, ProviderRead,
    binding::{ReadAuthority, SeatKey, read_joined},
};

const THREAD: &str = "thread";
const TUI: Seat = Seat {
    pid: CLI,
    create_time: CLI_START,
};
const WORKER: Seat = Seat {
    pid: HOST_PID,
    create_time: 1_000.0,
};
const GENERATION: Uuid = Uuid::from_u128(771);

#[derive(Clone, Copy)]
enum Caller {
    Disabled,
    Independent,
    Passive,
}

struct ReadEvidence {
    caller: Caller,
    worker_birth: Option<f64>,
    tui_birth: Option<f64>,
    host_windows: Vec<Seat>,
    connection_worker: Seat,
    connection_generation: Uuid,
    read_generation: Uuid,
    read_thread: &'static str,
    ephemeral: Option<bool>,
}

impl ReadEvidence {
    fn current() -> Self {
        Self {
            caller: Caller::Passive,
            worker_birth: Some(WORKER.create_time),
            tui_birth: Some(TUI.create_time),
            host_windows: vec![TUI],
            connection_worker: WORKER,
            connection_generation: GENERATION,
            read_generation: GENERATION,
            read_thread: THREAD,
            ephemeral: Some(false),
        }
    }
}

struct FixtureWindows(Vec<Seat>);

impl HostWindows for FixtureWindows {
    fn windows(&self, host_pid: u32) -> BoxFut<'_, Option<Vec<Seat>>> {
        Box::pin(async move { (host_pid == WORKER.pid).then(|| self.0.clone()) })
    }
}

async fn joined_read(scene: &Scene, evidence: ReadEvidence) -> CodexThreadSeatLookup {
    let authority = match evidence.caller {
        Caller::Disabled => ReadAuthority::Disabled,
        Caller::Independent => ReadAuthority::Independent,
        Caller::Passive => ReadAuthority::Passive {
            worker: evidence.connection_worker,
            generation: CodexConnectionGeneration(evidence.connection_generation),
        },
    };
    read_joined(
        &scene.fixture.pool,
        SeatKey {
            machine: MACHINE,
            session: SESSION,
        },
        authority,
        CodexThreadSeatRead::Observe,
        |seat| {
            let birth = match seat.pid {
                pid if pid == WORKER.pid => evidence.worker_birth,
                pid if pid == TUI.pid => evidence.tui_birth,
                _ => None,
            };
            birth.is_some_and(|birth| create_time_matches(birth, seat.create_time))
        },
        &FixtureWindows(evidence.host_windows),
        async |thread_id, _| {
            assert!(matches!(evidence.caller, Caller::Passive));
            assert_eq!(thread_id, THREAD);
            Some(ProviderRead {
                generation: CodexConnectionGeneration(evidence.read_generation),
                thread_id: evidence.read_thread.to_owned(),
                ephemeral: evidence.ephemeral,
                state: CodexThreadState::Idle,
            })
        },
    )
    .await
    .expect("joined reader queries must succeed")
}

async fn prove_window(scene: &Scene) -> anyhow::Result<()> {
    assert_eq!(scene.prove(SESSION).await, BOUND);
    scene.assert_linked().await
}

async fn register_worker(scene: &Scene) -> anyhow::Result<()> {
    let machine = MACHINE.to_string();
    let hosts = ThreadHosts::new(&scene.fixture.pool, &machine);
    let worker = ThreadHost {
        pid: i32::try_from(WORKER.pid)?,
        create_time: WORKER.create_time,
    };
    assert!(hosts.register(THREAD, worker, None).await?);
    assert_eq!(hosts.thread_host(THREAD).await?, Some(worker));
    Ok(())
}

async fn assert_bound(scene: &Scene) -> anyhow::Result<()> {
    let observation = joined_read(scene, ReadEvidence::current()).await;
    let CodexThreadSeatLookup::Bound(seat) = observation else {
        panic!("the P3 window and exact passive read must join to a bound seat: {observation:?}");
    };
    assert_eq!(seat.machine_id, MACHINE);
    assert_eq!(seat.session_id, SESSION);
    assert_eq!(seat.terminal_id, TERMINAL);
    assert_eq!(seat.terminal_epoch, EPOCH);
    assert_eq!(seat.tui, TUI);
    assert_eq!(seat.thread_id, THREAD);
    assert_eq!(seat.state, CodexThreadState::Idle);
    assert!(matches!(
        seat.worker,
        CodexWorkerEvidence::Live { process, .. } if process == WORKER
    ));
    let row = scene.fixture.session().await?;
    let pane = scene
        .fixture
        .pool
        .get()
        .await?
        .query_one("SELECT updated_at FROM terminals WHERE id=$1", &[&TERMINAL])
        .await?;
    assert_eq!(seat.row_updated_at, row.updated_at);
    assert_eq!(
        seat.terminal_updated_at,
        pane.try_get::<_, DateTime<Utc>>(0)?
    );
    Ok(())
}

#[test]
fn joined_read_requires_current_p3_thread_ownership() -> anyhow::Result<()> {
    with_scene(async |scene| {
        prove_window(&scene).await?;
        assert_eq!(
            joined_read(&scene, ReadEvidence::current()).await,
            CodexThreadSeatLookup::Unknown,
            "absence of a host row cannot prove an unbound seat"
        );

        let machine = MACHINE.to_string();
        let hosts = ThreadHosts::new(&scene.fixture.pool, &machine);
        let cli_hold = ThreadHost {
            pid: i32::try_from(TUI.pid)?,
            create_time: TUI.create_time,
        };
        hosts.hold_thread_for_cli(THREAD, cli_hold).await?;
        assert_eq!(
            joined_read(
                &scene,
                ReadEvidence {
                    worker_birth: Some(TUI.create_time),
                    connection_worker: TUI,
                    ..ReadEvidence::current()
                }
            )
            .await,
            CodexThreadSeatLookup::Unknown,
            "a pre-settlement CLI hold cannot prove a worker"
        );
        hosts.unregister(THREAD, Some(cli_hold)).await?;
        register_worker(&scene).await?;

        let client = scene.fixture.pool.get().await?;
        client
            .execute(
                "INSERT INTO session_startup_marks
                 (machine_id, source, external_id, cli_pid, cli_create_time)
                 VALUES ($1, 'codex', $2, $3, $4)",
                &[&machine, &THREAD, &cli_hold.pid, &cli_hold.create_time],
            )
            .await?;
        assert_eq!(
            joined_read(&scene, ReadEvidence::current()).await,
            CodexThreadSeatLookup::Unknown,
            "a CLI pin cannot coexist with shared-seat authority"
        );
        client
            .execute(
                "DELETE FROM session_startup_marks
                 WHERE machine_id=$1 AND source='codex' AND external_id=$2",
                &[&machine, &THREAD],
            )
            .await?;
        assert_bound(&scene).await?;
        client
            .execute(
                "UPDATE terminals SET host_epoch='stale-epoch' WHERE id=$1",
                &[&TERMINAL],
            )
            .await?;
        assert_eq!(
            joined_read(&scene, ReadEvidence::current()).await,
            CodexThreadSeatLookup::Unknown,
            "the pane and recorded host epoch must agree"
        );
        client
            .execute(
                "UPDATE terminals SET host_epoch=$2, session_id=NULL WHERE id=$1",
                &[&TERMINAL, &EPOCH],
            )
            .await?;
        assert_eq!(
            joined_read(&scene, ReadEvidence::current()).await,
            CodexThreadSeatLookup::Unknown,
            "a one-sided terminal context cannot establish ownership"
        );
        Ok(())
    })
}

#[test]
fn joined_read_requires_an_enabled_passive_caller() -> anyhow::Result<()> {
    with_scene(async |scene| {
        prove_window(&scene).await?;
        register_worker(&scene).await?;
        for caller in [Caller::Disabled, Caller::Independent] {
            assert_eq!(
                joined_read(
                    &scene,
                    ReadEvidence {
                        caller,
                        ..ReadEvidence::current()
                    }
                )
                .await,
                CodexThreadSeatLookup::Unknown
            );
        }
        assert_bound(&scene).await
    })
}

#[test]
fn joined_read_requires_fresh_birth_and_exact_stored_thread_evidence() -> anyhow::Result<()> {
    with_scene(async |scene| {
        prove_window(&scene).await?;
        register_worker(&scene).await?;
        let stale = [
            ReadEvidence {
                worker_birth: Some(3_000.0),
                ..ReadEvidence::current()
            },
            ReadEvidence {
                tui_birth: Some(3_000.0),
                ..ReadEvidence::current()
            },
            ReadEvidence {
                host_windows: vec![],
                ..ReadEvidence::current()
            },
            ReadEvidence {
                connection_worker: TUI,
                ..ReadEvidence::current()
            },
            ReadEvidence {
                read_generation: Uuid::from_u128(772),
                ..ReadEvidence::current()
            },
            ReadEvidence {
                read_thread: "another-thread",
                ..ReadEvidence::current()
            },
            ReadEvidence {
                ephemeral: None,
                ..ReadEvidence::current()
            },
            ReadEvidence {
                ephemeral: Some(true),
                ..ReadEvidence::current()
            },
        ];
        for evidence in stale {
            assert_eq!(
                joined_read(&scene, evidence).await,
                CodexThreadSeatLookup::Unknown
            );
        }
        assert_bound(&scene).await
    })
}
