#[cfg(unix)]
use std::fs;
use std::sync::Mutex;

use gobby_core::process_identity::{ProcessBirthIdentity, table::ProcessFacts};
use gobby_ingress::sessions::{
    coordinator::{StartupKey, StartupMark},
    lookup::BindingRow,
    seat_search::SeatOwner,
};
use gobby_workflows::event::HookEvent;
use serde_json::json;

use super::*;

const HUB: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);
const PREDECESSOR: Uuid = Uuid::from_u128(3);
const THREAD: &str = "0000000f-4240-7000-8000-000000000000";
const ROLLOUT: &str = "/fixture/seat/rollout.jsonl";
const CWD: &str = "/fixture/seat";
const SEAT: Seat = Seat {
    pid: 42,
    create_time: 900.0,
};

#[derive(Debug, PartialEq)]
enum Call {
    Origin(String, String),
    Owner(String, Seat),
    Predecessor(Uuid, String, Seat),
}

struct Reads {
    calls: Mutex<Vec<Call>>,
    origin: Option<&'static str>,
    owner: SeatOwner,
    predecessor: Result<Option<PersistedClearSeat>, DispatchError>,
}

impl Default for Reads {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            origin: Some("codex-tui"),
            owner: SeatOwner::Recorded,
            predecessor: Ok(Some(PersistedClearSeat {
                id: PREDECESSOR,
                machine_id: HUB,
                seat: SEAT,
            })),
        }
    }
}

impl ClearSeatReads for Reads {
    fn rollout_origin<'a>(
        &'a self,
        path: &'a Path,
        thread_id: &'a str,
    ) -> BoxFut<'a, Option<String>> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Origin(path.display().to_string(), thread_id.into()));
        Box::pin(async { self.origin.map(str::to_owned) })
    }

    fn predecessor<'a>(
        &'a self,
        machine_id: Uuid,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<Option<PersistedClearSeat>, DispatchError>> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Predecessor(machine_id, thread_id.into(), seat));
        Box::pin(async { self.predecessor.clone() })
    }
}

impl SeatOwners for Reads {
    fn seat_owner<'a>(
        &'a self,
        hub_machine: &'a str,
        pid: u32,
        create_time: f64,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Owner(hub_machine.into(), Seat { pid, create_time }));
        Box::pin(async { Ok(self.owner) })
    }
}

struct NoStartupMarks;

impl StartupRegistration for NoStartupMarks {
    fn read_mark<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        panic!("clear resolution must not read a startup mark")
    }

    fn register<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _event: &'a HookEvent,
        _mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        panic!("clear resolution must not register a session")
    }

    fn delete_mark<'a>(&'a self, _key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        panic!("clear resolution must not consume a startup mark")
    }
}

fn request() -> ClearSeatRequest<'static> {
    ClearSeatRequest {
        scope: EpochScope::Local,
        machine_id: HUB,
        source: SessionSource::Codex,
        thread_id: THREAD,
        rollout_path: Some(Path::new(ROLLOUT)),
        cwd: Some(Path::new(CWD)),
        witness: Some(ClearSeatWitness::Caller(SEAT)),
        reported_predecessor: Some(PREDECESSOR),
    }
}

fn process_facts(created_at: f64, args: &[&str]) -> ProcessFacts {
    ProcessFacts {
        birth: ProcessBirthIdentity {
            name: "codex".into(),
            created_at,
        },
        argv: std::iter::once("codex")
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect(),
        cwd: CWD.into(),
        parent_pid: 1,
    }
}

fn process(pid: u32, facts: &ProcessFacts) -> SeatProcess<'_> {
    SeatProcess {
        pid,
        facts,
        codex_parent: false,
        managed_run: false,
    }
}

fn origin_call() -> Call {
    Call::Origin(ROLLOUT.into(), THREAD.into())
}

fn owner_call() -> Call {
    Call::Owner(HUB.to_string(), SEAT)
}

fn predecessor_call() -> Call {
    Call::Predecessor(HUB, THREAD.into(), SEAT)
}

async fn resolve(
    request: ClearSeatRequest<'_>,
    reads: &Reads,
) -> Result<ClearSeatOutcome, DispatchError> {
    let facts = process_facts(SEAT.create_time, &[]);
    resolve_clear_seat(
        HUB,
        request,
        &NoStartupMarks,
        reads,
        reads,
        &[process(SEAT.pid, &facts)],
    )
    .await
}

#[tokio::test]
async fn verified_tui_maps_to_persisted_predecessor_for_caller_and_launch() {
    for (witness, reported) in [
        (ClearSeatWitness::Caller(SEAT), Some(PREDECESSOR)),
        (ClearSeatWitness::Launch(SEAT), None),
    ] {
        let reads = Reads::default();
        let request = ClearSeatRequest {
            witness: Some(witness),
            reported_predecessor: reported,
            ..request()
        };
        assert_eq!(
            resolve(request, &reads).await.unwrap(),
            ClearSeatOutcome::Verified {
                predecessor: PREDECESSOR,
                seat: SEAT
            },
        );
        assert_eq!(
            *reads.calls.lock().unwrap(),
            [origin_call(), owner_call(), predecessor_call()]
        );
    }
}

#[tokio::test]
async fn headless_rollout_preserves_origin_without_seat_or_predecessor_lookup() {
    let reads = Reads {
        origin: Some("codex-sdk"),
        ..Reads::default()
    };
    assert_eq!(
        resolve(request(), &reads).await.unwrap(),
        ClearSeatOutcome::Headless {
            originator: "codex-sdk".into()
        },
    );
    assert_eq!(*reads.calls.lock().unwrap(), [origin_call()]);
}

#[tokio::test]
async fn unresolved_rollout_is_pending_without_a_seat_search() {
    let reads = Reads {
        origin: None,
        ..Reads::default()
    };
    assert_eq!(
        resolve(request(), &reads).await.unwrap(),
        ClearSeatOutcome::Pending
    );
    assert_eq!(*reads.calls.lock().unwrap(), [origin_call()]);

    let reads = Reads::default();
    let request = ClearSeatRequest {
        rollout_path: None,
        ..request()
    };
    assert_eq!(
        resolve(request, &reads).await.unwrap(),
        ClearSeatOutcome::Pending
    );
    assert!(reads.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reported_predecessor_without_trusted_witness_cannot_trigger_reads() {
    let reads = Reads::default();
    let request = ClearSeatRequest {
        witness: None,
        ..request()
    };
    assert_eq!(
        resolve(request, &reads).await.unwrap(),
        ClearSeatOutcome::Pending
    );
    assert!(reads.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn verified_birth_is_required_before_seat_search() {
    let reads = Reads::default();
    let stale = ClearSeatWitness::Launch(Seat {
        create_time: 899.75,
        ..SEAT
    });
    let request = ClearSeatRequest {
        witness: Some(stale),
        ..request()
    };
    assert_eq!(
        resolve(request, &reads).await.unwrap(),
        ClearSeatOutcome::Pending
    );
    assert_eq!(*reads.calls.lock().unwrap(), [origin_call()]);
}

#[tokio::test]
async fn foreign_or_non_codex_request_is_refused_before_reads() {
    for request in [
        ClearSeatRequest {
            machine_id: OTHER,
            ..request()
        },
        ClearSeatRequest {
            source: SessionSource::Claude,
            ..request()
        },
    ] {
        let reads = Reads::default();
        assert!(matches!(
            resolve(request, &reads).await,
            Err(DispatchError::CallerScopeRefused)
        ));
        assert!(reads.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn mismatched_reported_id_cannot_redirect_the_verified_birth() {
    let reads = Reads::default();
    let request = ClearSeatRequest {
        reported_predecessor: Some(OTHER),
        ..request()
    };
    assert_eq!(
        resolve(request, &reads).await.unwrap(),
        ClearSeatOutcome::Pending
    );
    assert_eq!(
        *reads.calls.lock().unwrap(),
        [origin_call(), owner_call(), predecessor_call()]
    );
}

#[tokio::test]
async fn unowned_or_possible_seat_stops_before_predecessor_lookup() {
    for owner in [SeatOwner::None, SeatOwner::Possible] {
        let reads = Reads {
            owner,
            ..Reads::default()
        };
        assert_eq!(
            resolve(request(), &reads).await.unwrap(),
            ClearSeatOutcome::Pending
        );
        assert_eq!(*reads.calls.lock().unwrap(), [origin_call(), owner_call()]);
    }
}

#[tokio::test]
async fn persisted_foreign_or_wrong_birth_is_refused() {
    let local = PersistedClearSeat {
        id: PREDECESSOR,
        machine_id: HUB,
        seat: SEAT,
    };
    for candidate in [
        None,
        Some(PersistedClearSeat {
            machine_id: OTHER,
            ..local
        }),
        Some(PersistedClearSeat {
            seat: Seat {
                pid: SEAT.pid + 1,
                ..SEAT
            },
            ..local
        }),
        Some(PersistedClearSeat {
            seat: Seat {
                create_time: 880.0,
                ..SEAT
            },
            ..local
        }),
    ] {
        let reads = Reads {
            predecessor: Ok(candidate),
            ..Reads::default()
        };
        assert_eq!(
            resolve(request(), &reads).await.unwrap(),
            ClearSeatOutcome::Pending
        );
        assert_eq!(
            *reads.calls.lock().unwrap(),
            [origin_call(), owner_call(), predecessor_call()]
        );
    }
}

#[tokio::test]
async fn several_eligible_processes_refuse_adoption_before_owner_lookup() {
    let reads = Reads::default();
    let facts = process_facts(SEAT.create_time, &[]);
    let other = process_facts(902.0, &[]);
    let processes = [process(SEAT.pid, &facts), process(SEAT.pid + 1, &other)];
    assert_eq!(
        resolve_clear_seat(HUB, request(), &NoStartupMarks, &reads, &reads, &processes)
            .await
            .unwrap(),
        ClearSeatOutcome::Pending,
    );
    assert_eq!(*reads.calls.lock().unwrap(), [origin_call()]);
}

#[tokio::test]
async fn argv_match_does_not_override_the_verified_process() {
    let reads = Reads::default();
    let facts = process_facts(SEAT.create_time, &[]);
    let names_thread = process_facts(902.0, &[THREAD]);
    let processes = [
        process(SEAT.pid, &facts),
        process(SEAT.pid + 1, &names_thread),
    ];
    assert_eq!(
        resolve_clear_seat(HUB, request(), &NoStartupMarks, &reads, &reads, &processes)
            .await
            .unwrap(),
        ClearSeatOutcome::Pending,
    );
    assert_eq!(*reads.calls.lock().unwrap(), [origin_call()]);
}

#[tokio::test]
async fn predecessor_read_failure_is_not_reclassified_as_headless() {
    let reads = Reads {
        predecessor: Err(DispatchError::SeamUnavailable),
        ..Reads::default()
    };
    assert!(matches!(
        resolve(request(), &reads).await,
        Err(DispatchError::SeamUnavailable)
    ));
    assert_eq!(
        *reads.calls.lock().unwrap(),
        [origin_call(), owner_call(), predecessor_call()]
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_clear_seat_refuses_before_reading_rollout() -> anyhow::Result<()> {
    use gobby_core::postgres_pool::PoolSettings;

    let temp = tempfile::tempdir()?;
    let rollout = temp.path().join("rollout.jsonl");
    let bytes = header(THREAD, "codex-tui");
    std::fs::write(&rollout, &bytes)?;
    let pool = Pool::build(
        "postgresql://127.0.0.1:9/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-windows-clear-seat-refusal-test".to_owned(),
            acquire_timeout: std::time::Duration::from_secs(1),
        },
    )?;
    let seat = HubClearSeat::new(&pool, HUB, vec![temp.path().to_path_buf()].into());
    let request = ClearSeatRequest {
        rollout_path: Some(&rollout),
        cwd: Some(temp.path()),
        ..request()
    };

    assert!(matches!(
        seat.resolve(request, &NoStartupMarks, &[]).await,
        Err(DispatchError::SeamUnavailable)
    ));
    assert_eq!(std::fs::read_to_string(&rollout)?, bytes);
    Ok(())
}

fn header(thread: &str, originator: &str) -> String {
    format!(
        "{}\n",
        json!({"type": "session_meta", "payload": {"id": thread, "originator": originator}})
    )
}

#[cfg(unix)]
#[test]
fn rollout_origin_requires_confined_regular_file_and_matching_first_header() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let path = root.join("rollout.jsonl");
    let roots = [root.clone()];

    for originator in ["codex-tui", "codex-sdk"] {
        fs::write(&path, header(THREAD, originator)).unwrap();
        assert_eq!(
            read_rollout_origin(&roots, &path, THREAD).as_deref(),
            Some(originator)
        );
    }
    for contents in [
        header("other-thread", "codex-tui"),
        header(THREAD, ""),
        "{}\n".to_owned() + &header(THREAD, "codex-tui"),
        " ".repeat(1 << 20) + &header(THREAD, "codex-tui"),
    ] {
        fs::write(&path, contents).unwrap();
        assert_eq!(read_rollout_origin(&roots, &path, THREAD), None);
    }
    assert_eq!(read_rollout_origin(&roots, &root, THREAD), None);
    assert_eq!(
        read_rollout_origin(&roots, &root.join("missing.jsonl"), THREAD),
        None
    );

    let outside = tempfile::tempdir().unwrap();
    let foreign = outside.path().join("rollout.jsonl");
    fs::write(&foreign, header(THREAD, "codex-tui")).unwrap();
    assert_eq!(read_rollout_origin(&roots, &foreign, THREAD), None);
}

#[cfg(unix)]
#[test]
fn rollout_origin_refuses_final_and_intermediate_symlinks() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let path = root.join("rollout.jsonl");
    let roots = [root.clone()];
    fs::write(&path, header(THREAD, "codex-tui")).unwrap();
    assert_eq!(
        read_rollout_origin(&roots, &path, THREAD).as_deref(),
        Some("codex-tui")
    );

    let link = root.join("link.jsonl");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert_eq!(read_rollout_origin(&roots, &link, THREAD), None);
    let linked_parent = root.join("link");
    std::os::unix::fs::symlink(&root, &linked_parent).unwrap();
    assert_eq!(
        read_rollout_origin(&roots, &linked_parent.join("rollout.jsonl"), THREAD),
        None
    );
}
