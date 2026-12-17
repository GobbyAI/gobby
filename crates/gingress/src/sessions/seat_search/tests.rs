use std::sync::Mutex;

use gobby_core::process_identity::ProcessBirthIdentity;
use gobby_workflows::event::HookEvent;
use uuid::Uuid;

use super::super::{
    coordinator::{StartupKey, StartupMark},
    lookup::BindingRow,
};
use super::*;

const HUB: &str = "81f60000-0000-4000-8000-000000000001";
const THREAD: &str = "0000000f-4240-7000-8000-000000000000"; // Unix second 1000
const CWD: &str = "/fixture/seat-search";

struct Script {
    mark: Result<Option<StartupMark>, DispatchError>,
    owners: Vec<(u32, Result<SeatOwner, DispatchError>)>,
    calls: Mutex<Vec<u32>>,
}

impl Script {
    fn new(owners: &[(u32, Result<SeatOwner, DispatchError>)]) -> Self {
        Self {
            mark: Ok(Some(StartupMark { cli_pid: None })),
            owners: owners.to_vec(),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl StartupRegistration for Script {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        assert_eq!(
            key,
            StartupKey {
                machine_id: HUB,
                source: SessionSource::Codex,
                external_id: THREAD,
            }
        );
        self.calls.lock().unwrap().push(0);
        Box::pin(async { self.mark.clone() })
    }

    fn register<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _event: &'a HookEvent,
        _mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        panic!("the search cannot write sessions")
    }

    fn delete_mark<'a>(&'a self, _key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        panic!("the search cannot consume a mark")
    }
}

impl SeatOwners for Script {
    fn seat_owner<'a>(
        &'a self,
        hub_machine: &'a str,
        pid: u32,
        _create_time: f64,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>> {
        assert_eq!(hub_machine, HUB);
        self.calls.lock().unwrap().push(pid);
        let answer = self
            .owners
            .iter()
            .find(|(expected_pid, _)| *expected_pid == pid)
            .expect("scripted owner read");
        Box::pin(async move { answer.1.clone() })
    }
}

fn request() -> SeatSearch<'static> {
    SeatSearch {
        scope: EpochScope::Local,
        hub_machine: HUB,
        source: SessionSource::Codex,
        thread_id: THREAD,
        cwd: Some(Path::new(CWD)),
        stored: Ok(StoredSeat::Absent),
        verified_clear: false,
    }
}

fn facts(at: f64, args: &[&str], cwd: &str) -> ProcessFacts {
    ProcessFacts {
        birth: ProcessBirthIdentity {
            name: "codex".into(),
            created_at: at,
        },
        argv: std::iter::once("codex")
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect(),
        cwd: cwd.into(),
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

#[tokio::test]
async fn seat_search_startup_mark_controls_fresh_search() {
    let older = facts(960.0, &[], CWD);
    let newer = facts(995.0, &[], CWD);
    let after_thread = facts(1001.0, &[], CWD);
    let other_cwd = facts(999.0, &[], "/fixture/other");
    let seats = [
        process(71, &newer),
        process(70, &older),
        process(72, &after_thread),
        process(73, &other_cwd),
    ];
    let absent = Script {
        mark: Ok(None),
        ..Script::new(&[])
    };
    assert_eq!(
        search(&absent, &absent, request(), &seats).await.unwrap(),
        None
    );
    let present = Script::new(&[(71, Ok(SeatOwner::None))]);
    assert_eq!(
        search(&present, &present, request(), &seats).await.unwrap(),
        Some(Seat {
            pid: 71,
            create_time: 995.0
        })
    );
    assert_eq!(*present.calls.lock().unwrap(), [0, 71]);
}

#[tokio::test]
async fn seat_search_fresh_refuses_recorded_and_possible_owners() {
    let older = facts(930.0, &[], CWD);
    let newest = facts(995.0, &[], CWD);
    let seats = [process(70, &older), process(71, &newest)];
    for owners in [
        &[(71, Ok(SeatOwner::Recorded))][..],
        &[(71, Ok(SeatOwner::Possible))][..],
    ] {
        let script = Script::new(owners);
        assert_eq!(
            search(&script, &script, request(), &seats).await.unwrap(),
            None
        );
        assert_eq!(*script.calls.lock().unwrap(), [0, 71]);
    }
}

#[tokio::test]
async fn seat_search_unowned_requires_one_unambiguous_aged_seat() {
    let first = facts(800.0, &[], CWD);
    let second = facts(900.0, &[], CWD);
    let resumed = facts(995.0, &["resume", "other-thread"], CWD);
    let managed = facts(997.0, &[], CWD);
    let seats = [
        process(81, &first),
        process(82, &second),
        process(83, &resumed),
        SeatProcess {
            managed_run: true,
            ..process(84, &managed)
        },
    ];
    let script = Script::new(&[(81, Ok(SeatOwner::Recorded)), (82, Ok(SeatOwner::None))]);
    assert_eq!(
        search(&script, &script, request(), &seats).await.unwrap(),
        Some(Seat {
            pid: 82,
            create_time: 900.0
        })
    );
    for owners in [
        &[(81, Ok(SeatOwner::None)), (82, Ok(SeatOwner::None))][..],
        &[(81, Ok(SeatOwner::None)), (82, Ok(SeatOwner::Possible))][..],
    ] {
        let script = Script::new(owners);
        assert_eq!(
            search(&script, &script, request(), &seats).await.unwrap(),
            None
        );
    }
}

#[tokio::test]
async fn seat_search_clear_requires_one_seat_with_a_recorded_owner() {
    let resumed = facts(995.0, &["resume", "earlier-thread"], CWD);
    let other = facts(980.0, &[], CWD);
    let managed = SeatProcess {
        managed_run: true,
        ..process(81, &resumed)
    };
    let script = Script::new(&[(81, Ok(SeatOwner::Recorded))]);
    let clear = || SeatSearch {
        stored: Ok(StoredSeat::PendingClear),
        verified_clear: true,
        ..request()
    };
    assert_eq!(
        search(&script, &script, clear(), std::slice::from_ref(&managed))
            .await
            .unwrap(),
        Some(Seat {
            pid: 81,
            create_time: 995.0
        })
    );
    assert_eq!(*script.calls.lock().unwrap(), [81]);
    let script = Script::new(&[]);
    assert_eq!(
        search(&script, &script, clear(), &[managed, process(82, &other)])
            .await
            .unwrap(),
        None
    );
    assert!(script.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn seat_search_keeps_resumed_and_recorded_identity_without_guessing() {
    let named = facts(700.0, &["resume", THREAD], CWD);
    let helper = facts(710.0, &["resume", THREAD], CWD);
    let script = Script::new(&[]);
    assert_eq!(
        search(
            &script,
            &script,
            request(),
            &[process(78, &helper), process(77, &named)]
        )
        .await
        .unwrap(),
        Some(Seat {
            pid: 77,
            create_time: 700.0
        })
    );
    let recorded = facts(950.0, &[], CWD);
    let prior = || SeatSearch {
        stored: Ok(StoredSeat::Recorded(Seat {
            pid: 81,
            create_time: 949.5,
        })),
        ..request()
    };
    assert_eq!(
        search(&script, &script, prior(), &[process(81, &recorded)])
            .await
            .unwrap(),
        Some(Seat {
            pid: 81,
            create_time: 950.0
        })
    );
    let reused = facts(995.0, &[], CWD);
    assert_eq!(
        search(&script, &script, prior(), &[process(81, &reused)])
            .await
            .unwrap(),
        None
    );
    assert!(script.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn seat_search_refuses_nonlocal_authority_and_propagates_reads() {
    let candidate = facts(995.0, &[], CWD);
    let seats = [process(81, &candidate)];
    let script = Script::new(&[(81, Err(DispatchError::SeamUnavailable))]);
    let remote = SeatSearch {
        scope: EpochScope::Remote(Uuid::from_u128(0x81f6)),
        ..request()
    };
    assert_eq!(
        search(&script, &script, remote, &seats).await,
        Err(DispatchError::CallerScopeRefused)
    );
    assert!(script.calls.lock().unwrap().is_empty());
    let unread = SeatSearch {
        stored: Err(DispatchError::SeamUnavailable),
        ..request()
    };
    let no_mark_read = Script {
        mark: Err(DispatchError::SeamUnavailable),
        ..Script::new(&[])
    };
    assert_eq!(
        search(&script, &script, unread, &seats).await,
        Err(DispatchError::SeamUnavailable)
    );
    assert_eq!(
        search(&no_mark_read, &no_mark_read, request(), &seats).await,
        Err(DispatchError::SeamUnavailable)
    );
    assert_eq!(
        search(&script, &script, request(), &seats).await,
        Err(DispatchError::SeamUnavailable)
    );
    assert_eq!(*script.calls.lock().unwrap(), [0, 81]);
}
