use std::sync::Mutex;

use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

use super::{ClaimHookInput, ClaimPorts, claim_hook};
use crate::pipeline::DispatchError;
use crate::sessions::cli_claim::{
    ClaimDecision, ClaimRefusal, Claimant, CliClaimStore, ProcessLiveness, ProvenCli,
    SessionRevival, StartupPin, TerminalOwner,
};
use crate::sessions::coordinator::StartupKey;
use crate::sessions::test_support::{EXTERNAL, HUB, ready};

const ROW: &str = "40000000-0000-4000-8000-000000000020";
const EXPIRED: &str = "40000000-0000-4000-8000-000000000021";
const SENT_PID: u32 = 9900;

const CLI: StartupPin = StartupPin {
    cli_pid: 4300,
    cli_create_time: 3000.5,
};

/// Scripted owner reads that log every call, so a skipped hook can prove it read nothing.
#[derive(Default)]
struct Store {
    live: Option<TerminalOwner>,
    expired: Option<String>,
    fail: bool,
    keys: Mutex<Vec<(String, &'static str, String)>>,
}

impl Store {
    fn owned_by_cli() -> Self {
        Self {
            live: Some(TerminalOwner {
                session_id: ROW.into(),
                owner_pid: Some(CLI.cli_pid),
                owner_create_time: Some(json!(CLI.cli_create_time)),
            }),
            ..Self::default()
        }
    }

    fn log(&self, key: StartupKey<'_>) {
        self.keys.lock().expect("key log").push((
            key.machine_id.to_owned(),
            key.source.as_str(),
            key.external_id.to_owned(),
        ));
    }

    fn keys(&self) -> Vec<(String, &'static str, String)> {
        self.keys.lock().expect("key log").clone()
    }
}

impl CliClaimStore for Store {
    fn live_terminal<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<TerminalOwner>, DispatchError>> {
        self.log(key);
        let answer = if self.fail {
            Err(read_failure())
        } else {
            Ok(self.live.clone())
        };
        Box::pin(async move { answer })
    }

    fn startup_pin<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupPin>, DispatchError>> {
        self.log(key);
        Box::pin(async { Ok(None) })
    }

    fn own_expired_terminal<'a>(
        &'a self,
        key: StartupKey<'a>,
        _cli: StartupPin,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        self.log(key);
        Box::pin(async move { Ok(self.expired.clone()) })
    }

    fn take_over<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _row: &'a TerminalOwner,
        _cli: StartupPin,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async { Ok(false) })
    }
}

/// Every recorded process is alive.
struct Liveness;

impl ProcessLiveness for Liveness {
    fn is_dead(&self, _pid: u32, _create_time: Option<f64>) -> bool {
        false
    }
}

/// Declines every revival and records each one asked for.
#[derive(Default)]
struct Revival {
    calls: Mutex<Vec<String>>,
}

impl Revival {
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
        Box::pin(async { Ok(false) })
    }
}

/// A Codex hook from the verified hub machine, naming its thread, from the CLI.
fn hook() -> ClaimHookInput<'static> {
    ClaimHookInput {
        machine: Some(HUB),
        source: Some("codex"),
        external_id: Some(EXTERNAL),
        claimant: Some(Claimant::Cli(CLI)),
        ..ClaimHookInput::default()
    }
}

/// A body whose terminal context names a parent pid of its own.
fn body() -> Value {
    json!({
        "session_id": EXTERNAL,
        "terminal_context": {"parent_pid": SENT_PID, "tty": "/dev/ttys009"},
    })
}

struct Run {
    decision: Result<Option<ClaimDecision>, DispatchError>,
    body: Value,
}

fn run(input: ClaimHookInput<'_>, store: &Store, revival: &Revival, mut body: Value) -> Run {
    let ports = ClaimPorts {
        store,
        liveness: &Liveness,
        revival,
    };
    let decision = ready(claim_hook(input, ports, &mut body));
    Run { decision, body }
}

fn proven() -> ClaimDecision {
    ClaimDecision::Proven(ProvenCli::for_test(CLI.cli_pid, CLI.cli_create_time, None))
}

#[test]
fn an_agent_run_or_git_hook_is_the_empty_claim_and_reads_nothing() {
    for (case, input) in [
        (
            "agent run",
            ClaimHookInput {
                agent_run: true,
                ..hook()
            },
        ),
        (
            "git",
            ClaimHookInput {
                git_source: true,
                ..hook()
            },
        ),
    ] {
        let store = Store::owned_by_cli();
        let revival = Revival::default();
        let result = run(input, &store, &revival, body());
        assert_eq!(result.decision, Ok(None), "{case}");
        assert_eq!(result.body, body(), "{case}");
        assert!(store.keys().is_empty(), "{case}");
    }
}

#[test]
fn a_hook_missing_a_resolved_fact_is_the_empty_claim() {
    let cases = [
        (
            "no verified machine",
            ClaimHookInput {
                machine: None,
                ..hook()
            },
            body(),
        ),
        (
            "no source",
            ClaimHookInput {
                source: None,
                ..hook()
            },
            body(),
        ),
        (
            "an unknown source",
            ClaimHookInput {
                source: Some("fixture-cli"),
                ..hook()
            },
            body(),
        ),
        (
            "no provider thread",
            ClaimHookInput {
                external_id: None,
                ..hook()
            },
            body(),
        ),
        ("a body that is not an object", hook(), json!(["fixture"])),
    ];
    for (case, input, sent) in cases {
        let store = Store::owned_by_cli();
        let revival = Revival::default();
        let result = run(input, &store, &revival, sent.clone());
        assert_eq!(result.decision, Ok(None), "{case}");
        assert_eq!(result.body, sent, "{case}");
        assert!(store.keys().is_empty(), "{case}");
    }
}

#[test]
fn the_decision_reads_the_verified_machine_source_and_thread() {
    let store = Store::owned_by_cli();
    let revival = Revival::default();
    let result = run(hook(), &store, &revival, body());
    assert_eq!(result.decision, Ok(Some(proven())));
    assert_eq!(
        store.keys()[0],
        (HUB.to_owned(), "codex", EXTERNAL.to_owned())
    );
}

#[test]
fn a_proven_cli_is_stamped_as_the_bodys_parent_pid() {
    for (case, sent, expected) in [
        (
            "a sent pid is replaced",
            body(),
            json!({"parent_pid": CLI.cli_pid, "tty": "/dev/ttys009"}),
        ),
        (
            "a missing context is created",
            json!({"session_id": EXTERNAL}),
            json!({"parent_pid": CLI.cli_pid}),
        ),
        (
            "a context that is not an object is replaced",
            json!({"session_id": EXTERNAL, "terminal_context": "fixture"}),
            json!({"parent_pid": CLI.cli_pid}),
        ),
    ] {
        let store = Store::owned_by_cli();
        let revival = Revival::default();
        let result = run(hook(), &store, &revival, sent);
        assert_eq!(result.decision, Ok(Some(proven())), "{case}");
        assert_eq!(result.body["terminal_context"], expected, "{case}");
        assert_eq!(result.body["session_id"], json!(EXTERNAL), "{case}");
    }
}

#[test]
fn an_unproven_hook_has_its_parent_pid_removed() {
    for claimant in [Claimant::Daemon, Claimant::NoCli] {
        let store = Store::default();
        let revival = Revival::default();
        let input = ClaimHookInput {
            claimant: Some(claimant),
            ..hook()
        };
        let result = run(input, &store, &revival, body());
        assert_eq!(
            result.decision,
            Ok(Some(ClaimDecision::Unproven)),
            "{claimant:?}"
        );
        assert_eq!(
            result.body["terminal_context"],
            json!({"tty": "/dev/ttys009"}),
            "{claimant:?}"
        );
    }
}

#[test]
fn a_refusal_propagates_and_leaves_the_body_as_sent() {
    let store = Store::owned_by_cli();
    let revival = Revival::default();
    let input = ClaimHookInput {
        claimant: None,
        ..hook()
    };
    let result = run(input, &store, &revival, body());
    assert_eq!(
        result.decision,
        Ok(Some(ClaimDecision::Refused(
            ClaimRefusal::ClaimantUnverified
        )))
    );
    assert_eq!(result.body, body());
}

#[test]
fn only_a_start_may_pin_a_thread_with_no_row() {
    let unpinned = ClaimDecision::Refused(ClaimRefusal::StartupUnpinned);
    for (start, expected, pid) in [
        (true, proven(), json!(CLI.cli_pid)),
        (false, unpinned, json!(SENT_PID)),
    ] {
        let store = Store::default();
        let revival = Revival::default();
        let input = ClaimHookInput { start, ..hook() };
        let result = run(input, &store, &revival, body());
        assert_eq!(result.decision, Ok(Some(expected)), "start {start}");
        assert_eq!(
            result.body["terminal_context"]["parent_pid"], pid,
            "start {start}"
        );
    }
}

#[test]
fn a_session_end_brings_no_row_back() {
    for (end, revived) in [(true, Vec::<String>::new()), (false, vec![EXPIRED.into()])] {
        let store = Store {
            expired: Some(EXPIRED.into()),
            ..Store::default()
        };
        let revival = Revival::default();
        let input = ClaimHookInput { end, ..hook() };
        let result = run(input, &store, &revival, body());
        assert_eq!(
            result.decision,
            Ok(Some(ClaimDecision::Refused(ClaimRefusal::StartupUnpinned))),
            "end {end}"
        );
        assert_eq!(revival.calls(), revived, "end {end}");
    }
}

#[test]
fn an_owner_read_failure_propagates_and_leaves_the_body_as_sent() {
    let store = Store {
        fail: true,
        ..Store::owned_by_cli()
    };
    let revival = Revival::default();
    let result = run(hook(), &store, &revival, body());
    assert_eq!(result.decision, Err(read_failure()));
    assert_eq!(result.body, body());
}

fn read_failure() -> DispatchError {
    DispatchError::ProjectUnavailable {
        reason: "fixture owner read failed".into(),
    }
}
