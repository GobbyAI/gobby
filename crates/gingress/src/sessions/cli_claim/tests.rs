use std::{collections::VecDeque, sync::Mutex};

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::SessionSource;
use serde_json::{Value, json};

use super::{
    ClaimDecision, ClaimRefusal, Claimant, CliClaimStore, ProcessLiveness, ProvenCli,
    SessionRevival, StartupPin, TerminalOwner, create_time_matches, decide_cli_claim, same_process,
};
use crate::pipeline::DispatchError;
use crate::sessions::coordinator::StartupKey;
use crate::sessions::test_support::{EXTERNAL, HUB, ready};

const ROW: &str = "40000000-0000-4000-8000-000000000010";
const EXPIRED: &str = "40000000-0000-4000-8000-000000000011";

const CLI: StartupPin = StartupPin {
    cli_pid: 4100,
    cli_create_time: 1000.25,
};
const OTHER_CLI: StartupPin = StartupPin {
    cli_pid: 4200,
    cli_create_time: 2000.5,
};

fn key() -> StartupKey<'static> {
    StartupKey {
        machine_id: HUB,
        source: SessionSource::Codex,
        external_id: EXTERNAL,
    }
}

fn owned_by(pid: u32, create_time: Value) -> TerminalOwner {
    TerminalOwner {
        session_id: ROW.into(),
        owner_pid: Some(pid),
        owner_create_time: Some(create_time),
    }
}

fn proven(displaced: Option<StartupPin>) -> ClaimDecision {
    ClaimDecision::Proven(ProvenCli::for_test(
        CLI.cli_pid,
        CLI.cli_create_time,
        displaced,
    ))
}

fn refused(refusal: ClaimRefusal) -> ClaimDecision {
    ClaimDecision::Refused(refusal)
}

/// Scripted session-owner answers. Each `live_terminal` read takes the next scripted
/// row, and the last one repeats.
#[derive(Default)]
struct Store {
    live: Mutex<VecDeque<Option<TerminalOwner>>>,
    pin: Option<StartupPin>,
    expired: Option<String>,
    take_over_wins: bool,
    take_overs: Mutex<Vec<(TerminalOwner, StartupPin)>>,
    expired_reads: Mutex<Vec<StartupPin>>,
}

impl Store {
    fn live(rows: impl IntoIterator<Item = Option<TerminalOwner>>) -> Self {
        Self {
            live: Mutex::new(rows.into_iter().collect()),
            ..Self::default()
        }
    }

    fn take_overs(&self) -> Vec<(TerminalOwner, StartupPin)> {
        self.take_overs.lock().expect("take-over log").clone()
    }

    fn expired_reads(&self) -> Vec<StartupPin> {
        self.expired_reads.lock().expect("expired log").clone()
    }
}

impl CliClaimStore for Store {
    fn live_terminal<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<TerminalOwner>, DispatchError>> {
        let mut rows = self.live.lock().expect("live rows");
        let row = if rows.len() > 1 {
            rows.pop_front().flatten()
        } else {
            rows.front().cloned().flatten()
        };
        Box::pin(async move { Ok(row) })
    }

    fn startup_pin<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupPin>, DispatchError>> {
        Box::pin(async move { Ok(self.pin) })
    }

    fn own_expired_terminal<'a>(
        &'a self,
        _key: StartupKey<'a>,
        cli: StartupPin,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        self.expired_reads.lock().expect("expired log").push(cli);
        Box::pin(async move { Ok(self.expired.clone()) })
    }

    fn take_over<'a>(
        &'a self,
        _key: StartupKey<'a>,
        row: &'a TerminalOwner,
        cli: StartupPin,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        self.take_overs
            .lock()
            .expect("take-over log")
            .push((row.clone(), cli));
        Box::pin(async move { Ok(self.take_over_wins) })
    }
}

/// Answers liveness from a fixed set of dead pids and records each question.
#[derive(Default)]
struct Liveness {
    dead: Vec<u32>,
    asked: Mutex<Vec<(u32, Option<f64>)>>,
}

impl Liveness {
    fn dead(pids: &[u32]) -> Self {
        Self {
            dead: pids.to_vec(),
            ..Self::default()
        }
    }

    fn asked(&self) -> Vec<(u32, Option<f64>)> {
        self.asked.lock().expect("liveness log").clone()
    }
}

impl ProcessLiveness for Liveness {
    fn is_dead(&self, pid: u32, create_time: Option<f64>) -> bool {
        self.asked
            .lock()
            .expect("liveness log")
            .push((pid, create_time));
        self.dead.contains(&pid)
    }
}

struct Revival {
    revives: bool,
    calls: Mutex<Vec<String>>,
}

impl Revival {
    fn new(revives: bool) -> Self {
        Self {
            revives,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("revival log").clone()
    }
}

impl SessionRevival for Revival {
    fn revive<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Result<bool, DispatchError>> {
        self.calls
            .lock()
            .expect("revival log")
            .push(session_id.to_owned());
        Box::pin(async move { Ok(self.revives) })
    }
}

fn decide(
    store: &Store,
    liveness: &Liveness,
    revival: Option<&Revival>,
    claimant: Option<Claimant>,
    start: bool,
) -> Result<ClaimDecision, DispatchError> {
    let revival = revival.map(|revival| revival as &dyn SessionRevival);
    ready(decide_cli_claim(
        store,
        liveness,
        revival,
        claimant,
        key(),
        start,
    ))
}

#[test]
fn create_times_match_only_within_one_second() {
    assert!(create_time_matches(1000.0, 1000.0));
    assert!(create_time_matches(1000.0, 1000.99));
    assert!(create_time_matches(1000.99, 1000.0));
    assert!(!create_time_matches(1000.0, 1001.0));
    assert!(!create_time_matches(1001.0, 1000.0));
}

#[test]
fn a_process_is_named_by_its_pid_and_a_numeric_start_time() {
    assert!(same_process(CLI, CLI.cli_pid, Some(&json!(1000.75))));
    assert!(same_process(CLI, CLI.cli_pid, Some(&json!(1000))));
    assert!(!same_process(CLI, OTHER_CLI.cli_pid, Some(&json!(1000.25))));
    assert!(!same_process(CLI, CLI.cli_pid, Some(&json!(1001.25))));
    for stored in [
        None,
        Some(json!("1000.25")),
        Some(json!(true)),
        Some(json!(null)),
    ] {
        assert!(
            !same_process(CLI, CLI.cli_pid, stored.as_ref()),
            "{stored:?} names no process"
        );
    }
}

#[test]
fn an_unresolved_claimant_is_refused_before_any_read() {
    let store = Store::live([Some(owned_by(CLI.cli_pid, json!(1000.25)))]);
    let liveness = Liveness::default();
    for start in [true, false] {
        assert_eq!(
            decide(&store, &liveness, None, None, start),
            Ok(refused(ClaimRefusal::ClaimantUnverified))
        );
    }
    assert!(store.take_overs().is_empty());
}

#[test]
fn a_daemon_replay_runs_unproven_and_touches_nothing() {
    let store = Store {
        take_over_wins: true,
        ..Store::live([Some(owned_by(OTHER_CLI.cli_pid, json!(2000.5)))])
    };
    let liveness = Liveness::dead(&[OTHER_CLI.cli_pid]);
    for start in [true, false] {
        assert_eq!(
            decide(&store, &liveness, None, Some(Claimant::Daemon), start),
            Ok(ClaimDecision::Unproven)
        );
    }
    assert!(store.take_overs().is_empty());
    assert!(liveness.asked().is_empty());
}

#[test]
fn a_hook_with_no_cli_never_touches_a_live_row() {
    let store = Store::live([Some(owned_by(OTHER_CLI.cli_pid, json!(2000.5)))]);
    let liveness = Liveness::dead(&[OTHER_CLI.cli_pid]);
    for start in [true, false] {
        assert_eq!(
            decide(&store, &liveness, None, Some(Claimant::NoCli), start),
            Ok(refused(ClaimRefusal::ClaimantUnverified))
        );
    }
    assert!(store.take_overs().is_empty());
}

#[test]
fn a_hook_with_no_cli_and_no_live_row_runs_unproven() {
    let store = Store {
        pin: Some(OTHER_CLI),
        ..Store::live([None])
    };
    let liveness = Liveness::default();
    for start in [true, false] {
        assert_eq!(
            decide(&store, &liveness, None, Some(Claimant::NoCli), start),
            Ok(ClaimDecision::Unproven)
        );
    }
}

#[test]
fn a_live_row_with_no_stored_owner_runs_unproven() {
    for owner_create_time in [None, Some(json!(1000.25))] {
        let store = Store {
            take_over_wins: true,
            ..Store::live([Some(TerminalOwner {
                session_id: ROW.into(),
                owner_pid: None,
                owner_create_time,
            })])
        };
        let liveness = Liveness::default();
        for start in [true, false] {
            assert_eq!(
                decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), start),
                Ok(ClaimDecision::Unproven)
            );
        }
        assert!(store.take_overs().is_empty());
    }
}

#[test]
fn the_live_rows_own_cli_is_proven_within_clock_resolution() {
    let store = Store::live([Some(owned_by(CLI.cli_pid, json!(1000.9)))]);
    let liveness = Liveness::default();
    for start in [true, false] {
        assert_eq!(
            decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), start),
            Ok(proven(None))
        );
    }
    assert!(store.take_overs().is_empty());
    assert!(liveness.asked().is_empty());
}

#[test]
fn a_start_takes_over_a_row_whose_owner_is_proven_dead() {
    let row = owned_by(OTHER_CLI.cli_pid, json!(2000.5));
    let store = Store {
        take_over_wins: true,
        ..Store::live([Some(row.clone())])
    };
    let liveness = Liveness::dead(&[OTHER_CLI.cli_pid]);
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), true),
        Ok(proven(None))
    );
    assert_eq!(store.take_overs(), vec![(row, CLI)]);
    assert_eq!(liveness.asked(), vec![(OTHER_CLI.cli_pid, Some(2000.5))]);
}

#[test]
fn a_lost_take_over_is_refused() {
    let store = Store::live([Some(owned_by(OTHER_CLI.cli_pid, json!(2000.5)))]);
    let liveness = Liveness::dead(&[OTHER_CLI.cli_pid]);
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), true),
        Ok(refused(ClaimRefusal::ClaimantMismatch))
    );
    assert_eq!(store.take_overs().len(), 1);
}

#[test]
fn only_a_start_takes_over_from_a_dead_owner() {
    let store = Store {
        take_over_wins: true,
        ..Store::live([Some(owned_by(OTHER_CLI.cli_pid, json!(2000.5)))])
    };
    let liveness = Liveness::dead(&[OTHER_CLI.cli_pid]);
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), false),
        Ok(refused(ClaimRefusal::ClaimantMismatch))
    );
    assert!(store.take_overs().is_empty());
}

#[test]
fn a_start_never_takes_a_row_from_a_live_owner() {
    let store = Store {
        take_over_wins: true,
        ..Store::live([Some(owned_by(OTHER_CLI.cli_pid, json!(2000.5)))])
    };
    let liveness = Liveness::default();
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), true),
        Ok(refused(ClaimRefusal::ClaimantMismatch))
    );
    assert!(store.take_overs().is_empty());
}

#[test]
fn a_stored_start_time_that_is_not_a_number_proves_no_owner_and_no_death() {
    // The same pid with a string start time is not this CLI, and liveness gets no start
    // time, so a process that is still running is never taken from.
    let store = Store {
        take_over_wins: true,
        ..Store::live([Some(owned_by(CLI.cli_pid, json!("1000.25")))])
    };
    let liveness = Liveness::default();
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), true),
        Ok(refused(ClaimRefusal::ClaimantMismatch))
    );
    assert_eq!(liveness.asked(), vec![(CLI.cli_pid, None)]);
    assert!(store.take_overs().is_empty());
}

#[test]
fn the_pinned_cli_is_proven_with_no_live_row() {
    let store = Store {
        pin: Some(StartupPin {
            cli_pid: CLI.cli_pid,
            cli_create_time: 1000.5,
        }),
        ..Store::live([None])
    };
    let liveness = Liveness::default();
    for start in [true, false] {
        assert_eq!(
            decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), start),
            Ok(proven(None))
        );
    }
    assert!(liveness.asked().is_empty());
}

#[test]
fn a_later_hook_with_no_pin_is_refused_without_revival() {
    let store = Store {
        expired: Some(EXPIRED.into()),
        ..Store::live([None])
    };
    let liveness = Liveness::default();
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), false),
        Ok(refused(ClaimRefusal::StartupUnpinned))
    );
    assert!(store.expired_reads().is_empty());
}

#[test]
fn a_later_hook_revives_its_own_expired_row_and_is_decided_again() {
    let store = Store {
        expired: Some(EXPIRED.into()),
        ..Store::live([None, Some(owned_by(CLI.cli_pid, json!(1000.25)))])
    };
    let liveness = Liveness::default();
    let revival = Revival::new(true);
    assert_eq!(
        decide(
            &store,
            &liveness,
            Some(&revival),
            Some(Claimant::Cli(CLI)),
            false
        ),
        Ok(proven(None))
    );
    assert_eq!(revival.calls(), vec![EXPIRED.to_owned()]);
    assert_eq!(store.expired_reads(), vec![CLI]);
}

#[test]
fn a_revived_row_another_start_took_meanwhile_is_refused() {
    let store = Store {
        expired: Some(EXPIRED.into()),
        ..Store::live([None, Some(owned_by(OTHER_CLI.cli_pid, json!(2000.5)))])
    };
    let liveness = Liveness::default();
    let revival = Revival::new(true);
    assert_eq!(
        decide(
            &store,
            &liveness,
            Some(&revival),
            Some(Claimant::Cli(CLI)),
            false
        ),
        Ok(refused(ClaimRefusal::ClaimantMismatch))
    );
    assert_eq!(revival.calls().len(), 1);
}

#[test]
fn the_second_decision_after_revival_never_revives_again() {
    // Revival reported success but no live row appeared: the hook is refused as a hook
    // with no pin, and revival is asked only once.
    let store = Store {
        expired: Some(EXPIRED.into()),
        ..Store::live([None])
    };
    let liveness = Liveness::default();
    let revival = Revival::new(true);
    assert_eq!(
        decide(
            &store,
            &liveness,
            Some(&revival),
            Some(Claimant::Cli(CLI)),
            false
        ),
        Ok(refused(ClaimRefusal::StartupUnpinned))
    );
    assert_eq!(revival.calls(), vec![EXPIRED.to_owned()]);
    assert_eq!(store.expired_reads().len(), 1);
}

#[test]
fn a_declined_revival_is_refused_as_unpinned() {
    let store = Store {
        expired: Some(EXPIRED.into()),
        ..Store::live([None])
    };
    let liveness = Liveness::default();
    let revival = Revival::new(false);
    assert_eq!(
        decide(
            &store,
            &liveness,
            Some(&revival),
            Some(Claimant::Cli(CLI)),
            false
        ),
        Ok(refused(ClaimRefusal::StartupUnpinned))
    );
    assert_eq!(revival.calls().len(), 1);
}

#[test]
fn no_revival_runs_without_an_own_expired_row() {
    let store = Store::live([None]);
    let liveness = Liveness::default();
    let revival = Revival::new(true);
    assert_eq!(
        decide(
            &store,
            &liveness,
            Some(&revival),
            Some(Claimant::Cli(CLI)),
            false
        ),
        Ok(refused(ClaimRefusal::StartupUnpinned))
    );
    assert!(revival.calls().is_empty());
    assert_eq!(store.expired_reads(), vec![CLI]);
}

#[test]
fn a_later_hook_from_another_cli_than_the_pin_is_refused() {
    let store = Store {
        pin: Some(OTHER_CLI),
        expired: Some(EXPIRED.into()),
        ..Store::live([None])
    };
    let liveness = Liveness::dead(&[OTHER_CLI.cli_pid]);
    let revival = Revival::new(true);
    assert_eq!(
        decide(
            &store,
            &liveness,
            Some(&revival),
            Some(Claimant::Cli(CLI)),
            false
        ),
        Ok(refused(ClaimRefusal::ClaimantMismatch))
    );
    assert!(revival.calls().is_empty());
}

#[test]
fn a_start_with_no_pin_is_proven() {
    let store = Store::live([None]);
    let liveness = Liveness::default();
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), true),
        Ok(proven(None))
    );
}

#[test]
fn a_start_displaces_a_dead_pin() {
    let store = Store {
        pin: Some(OTHER_CLI),
        ..Store::live([None])
    };
    let liveness = Liveness::dead(&[OTHER_CLI.cli_pid]);
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), true),
        Ok(proven(Some(OTHER_CLI)))
    );
    assert_eq!(liveness.asked(), vec![(OTHER_CLI.cli_pid, Some(2000.5))]);
}

#[test]
fn a_start_never_displaces_a_live_pin() {
    let store = Store {
        pin: Some(OTHER_CLI),
        ..Store::live([None])
    };
    let liveness = Liveness::default();
    assert_eq!(
        decide(&store, &liveness, None, Some(Claimant::Cli(CLI)), true),
        Ok(refused(ClaimRefusal::ClaimantMismatch))
    );
}

#[test]
fn a_proven_cli_exposes_its_process_and_displaced_pin() {
    let cli = ProvenCli::for_test(CLI.cli_pid, CLI.cli_create_time, Some(OTHER_CLI));
    assert_eq!(cli.cli_pid(), CLI.cli_pid);
    assert_eq!(cli.create_time(), CLI.cli_create_time);
    assert_eq!(cli.displaced(), Some(OTHER_CLI));
}
