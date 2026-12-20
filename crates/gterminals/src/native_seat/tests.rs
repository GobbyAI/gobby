use std::collections::HashMap;

use chrono::{TimeZone, Utc};
use serde_json::json;

use super::*;
use crate::repository::{Backend, Ownership, State};

const CLI: u32 = 100;
const SHELL: u32 = 50;
const CLI_START: f64 = 2_000.0;
const SHELL_START: f64 = 1_000.0;
const TTY: &str = "/dev/ttys001";
const EPOCH: &str = "epoch-1";
const MACHINE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const TERMINAL: Uuid = Uuid::from_u128(5);

#[derive(Clone)]
struct FakeProcess {
    start: Result<f64, ProbeError>,
    name: String,
    app_server: bool,
    env: Option<HashMap<String, String>>,
    ancestors: Vec<u32>,
    facts: Result<TerminalFacts, ProbeError>,
}

#[derive(Default)]
struct FakeProbe(HashMap<u32, FakeProcess>);

impl FakeProbe {
    fn process(&self, pid: u32) -> Result<&FakeProcess, ProbeError> {
        self.0.get(&pid).ok_or(ProbeError::Gone)
    }

    fn edit(mut self, pid: u32, change: impl FnOnce(&mut FakeProcess)) -> Self {
        change(self.0.get_mut(&pid).expect("fixture pid"));
        self
    }
}

impl SeatProbe for FakeProbe {
    fn start_time(&self, pid: u32) -> Result<f64, ProbeError> {
        self.process(pid)?.start
    }

    fn name(&self, pid: u32) -> Result<String, ProbeError> {
        Ok(self.process(pid)?.name.clone())
    }

    fn cmdline_contains(&self, pid: u32, needle: &str) -> Result<bool, ProbeError> {
        Ok(needle == "app-server" && self.process(pid)?.app_server)
    }

    fn environment_match(&self, pid: u32, name: &str, expected: &str) -> EnvironmentMatch {
        match self.process(pid).map(|process| process.env.as_ref()) {
            Err(_) => EnvironmentMatch::Gone,
            Ok(None) => EnvironmentMatch::Unreadable,
            Ok(Some(env)) if env.get(name).map(String::as_str) == Some(expected) => {
                EnvironmentMatch::Match
            }
            Ok(Some(_)) => EnvironmentMatch::Different,
        }
    }

    fn environment_value(&self, pid: u32, name: &str) -> Result<Option<String>, ProbeError> {
        let env = self
            .process(pid)?
            .env
            .as_ref()
            .ok_or(ProbeError::Unreadable)?;
        Ok(env.get(name).cloned())
    }

    fn ancestors(&self, pid: u32) -> Result<Vec<u32>, ProbeError> {
        Ok(self.process(pid)?.ancestors.clone())
    }

    fn terminal_facts(&self, pid: u32) -> Result<TerminalFacts, ProbeError> {
        self.process(pid)?.facts.clone()
    }
}

fn facts(pgid: u32, foreground: Option<u32>, tty: Option<&str>) -> TerminalFacts {
    TerminalFacts {
        pgid,
        foreground_group: foreground,
        tty: tty.map(str::to_owned),
    }
}

/// A codex CLI in the foreground of TERMINAL's shell.
fn seated() -> FakeProbe {
    let env = HashMap::from([
        ("GOBBY_TERMINAL_ID".to_owned(), TERMINAL.to_string()),
        ("GOBBY_PANE_REF".to_owned(), "pane-1".to_owned()),
    ]);
    let cli = FakeProcess {
        start: Ok(CLI_START),
        name: "codex".into(),
        app_server: false,
        env: Some(env),
        ancestors: vec![60, SHELL, 1],
        facts: Ok(facts(CLI, Some(CLI), Some(TTY))),
    };
    let shell = FakeProcess {
        start: Ok(SHELL_START + 0.2),
        name: "zsh".into(),
        app_server: false,
        env: Some(HashMap::new()),
        ancestors: vec![1],
        facts: Ok(facts(SHELL, Some(CLI), Some(TTY))),
    };
    FakeProbe(HashMap::from([(CLI, cli), (SHELL, shell)]))
}

fn context(value: Value) -> Map<String, Value> {
    value.as_object().expect("object fixture").clone()
}

fn recorded() -> Map<String, Value> {
    context(json!({"parent_pid": CLI, "parent_create_time": CLI_START + 0.5}))
}

fn live_row() -> Terminal {
    let at = Utc
        .timestamp_opt(1_700_000_000, 0)
        .single()
        .expect("fixture time");
    Terminal {
        id: TERMINAL,
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Live,
        spawn_key: Some("fixture".into()),
        machine_id: MACHINE,
        project_id: PROJECT,
        session_id: None,
        agent_run_id: None,
        locator: None,
        locator_key: None,
        title: None,
        host_epoch: Some(EPOCH.into()),
        rows: None,
        cols: None,
        attempt_generation: 0,
        attempt_started_at: at,
        process: Some(json!({"pgid": SHELL, "start_time": SHELL_START})),
        unresolved_writes: json!([]),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: at,
        updated_at: at,
        liveness_at: None,
    }
}

fn session() -> SeatSession {
    SeatSession {
        id: Uuid::from_u128(1),
        machine_id: MACHINE,
        project_id: PROJECT,
        source: "codex".into(),
        external_id: "thread".into(),
        status: Some("active".into()),
        session_type: "terminal".into(),
        terminal_context: context(json!({"gobby_host_epoch": EPOCH})),
    }
}

#[test]
fn inspect_foreground_owned_within_one_second() {
    assert_eq!(
        inspect_foreground(&seated(), &recorded()),
        Foreground::Owned {
            pid: CLI,
            created_at: CLI_START
        }
    );
}

#[test]
fn inspect_foreground_ownerless_cases() {
    let cases: Vec<(&str, Map<String, Value>, FakeProbe)> = vec![
        (
            "start gap of exactly one second",
            context(json!({"parent_pid": CLI, "parent_create_time": CLI_START + 1.0})),
            seated(),
        ),
        (
            "parent_pid missing",
            context(json!({"parent_create_time": CLI_START})),
            seated(),
        ),
        (
            "parent_pid bool",
            context(json!({"parent_pid": true, "parent_create_time": CLI_START})),
            seated(),
        ),
        (
            "parent_pid zero",
            context(json!({"parent_pid": 0, "parent_create_time": CLI_START})),
            seated(),
        ),
        (
            "parent_create_time missing",
            context(json!({"parent_pid": CLI})),
            seated(),
        ),
        (
            "parent_create_time non-finite",
            context(json!({"parent_pid": CLI, "parent_create_time": "inf"})),
            seated(),
        ),
        (
            "parent_create_time non-numeric",
            context(json!({"parent_pid": CLI, "parent_create_time": "soon"})),
            seated(),
        ),
        ("process gone", recorded(), FakeProbe::default()),
        (
            "no foreground group",
            recorded(),
            seated().edit(CLI, |cli| cli.facts = Ok(facts(CLI, None, Some(TTY)))),
        ),
        (
            "group is not the foreground group",
            recorded(),
            seated().edit(CLI, |cli| cli.facts = Ok(facts(CLI, Some(77), Some(TTY)))),
        ),
    ];
    for (case, context, probe) in cases {
        assert_eq!(
            inspect_foreground(&probe, &context),
            Foreground::Ownerless,
            "{case}"
        );
    }
}

#[test]
fn inspect_foreground_indeterminate_when_unreadable() {
    let unreadable_start = seated().edit(CLI, |cli| cli.start = Err(ProbeError::Unreadable));
    let unreadable_facts = seated().edit(CLI, |cli| cli.facts = Err(ProbeError::Unreadable));
    for probe in [unreadable_start, unreadable_facts] {
        assert_eq!(
            inspect_foreground(&probe, &recorded()),
            Foreground::Indeterminate
        );
    }
}

#[test]
fn seat_context_returns_exact_seven_keys() {
    let expected = context(json!({
        "parent_pid": CLI,
        "parent_create_time": CLI_START,
        "parent_name": "codex",
        "tty": TTY,
        "gobby_terminal_id": TERMINAL.to_string(),
        "gobby_pane_ref": "pane-1",
        "gobby_host_epoch": EPOCH,
    }));
    let verified = seat_context(&seated(), &session(), &live_row(), CLI);
    assert_eq!(verified, Some(expected));
    let keys: Vec<String> = verified
        .into_iter()
        .flat_map(|map| map.into_iter().map(|(k, _)| k))
        .collect();
    assert_eq!(keys.len(), SEAT_KEYS.len());
    assert!(
        SEAT_KEYS
            .iter()
            .all(|key| keys.iter().any(|seen| seen == key))
    );
}

#[test]
fn seat_context_refusal_cases() {
    let other_epoch = SeatSession {
        terminal_context: context(json!({"gobby_host_epoch": "epoch-0"})),
        ..session()
    };
    let mut no_shell = live_row();
    no_shell.process = Some(json!({"start_time": SHELL_START}));
    let mut shell_start_missing = live_row();
    shell_start_missing.process = Some(json!({"pgid": SHELL}));
    let mut shell_start_bool = live_row();
    shell_start_bool.process = Some(json!({"pgid": SHELL, "start_time": true}));
    let cases: Vec<(&str, FakeProbe, SeatSession, Terminal)> = vec![
        (
            "env id differs",
            seated().edit(CLI, |cli| {
                if let Some(env) = cli.env.as_mut() {
                    env.insert("GOBBY_TERMINAL_ID".into(), Uuid::from_u128(9).to_string());
                }
            }),
            session(),
            live_row(),
        ),
        (
            "env unreadable",
            seated().edit(CLI, |cli| cli.env = None),
            session(),
            live_row(),
        ),
        ("stored epoch differs", seated(), other_epoch, live_row()),
        ("no shell pid", seated(), session(), no_shell),
        (
            "shell not an ancestor",
            seated().edit(CLI, |cli| cli.ancestors = vec![60, 1]),
            session(),
            live_row(),
        ),
        (
            "shell start missing",
            seated(),
            session(),
            shell_start_missing,
        ),
        ("shell start bool", seated(), session(), shell_start_bool),
        (
            "shell start off by one second",
            seated().edit(SHELL, |shell| shell.start = Ok(SHELL_START + 1.0)),
            session(),
            live_row(),
        ),
        (
            "tty differs",
            seated().edit(SHELL, |shell| {
                shell.facts = Ok(facts(SHELL, Some(CLI), Some("/dev/ttys002")));
            }),
            session(),
            live_row(),
        ),
        (
            "tty empty",
            seated().edit(CLI, |cli| cli.facts = Ok(facts(CLI, Some(CLI), Some("")))),
            session(),
            live_row(),
        ),
    ];
    for (case, probe, session, row) in cases {
        assert_eq!(seat_context(&probe, &session, &row, CLI), None, "{case}");
    }
}

#[test]
fn eligible_accepts_live_native_row() {
    assert!(eligible(&live_row(), &session()));
}

#[test]
fn eligible_rejects_each_field() {
    type Change = fn(&mut Terminal);
    let cases: Vec<(&str, Change)> = vec![
        ("not live", |row| row.state = State::Exited),
        ("other machine", |row| row.machine_id = Uuid::from_u128(8)),
        ("other project", |row| row.project_id = Uuid::from_u128(8)),
        ("agent run set", |row| {
            row.agent_run_id = Some(Uuid::from_u128(8))
        }),
        ("empty epoch", |row| row.host_epoch = Some(String::new())),
    ];
    for (case, change) in cases {
        let mut row = live_row();
        change(&mut row);
        assert!(!eligible(&row, &session()), "{case}");
    }
}

#[test]
fn foreground_cli_check_accepts_matching_source() {
    assert_eq!(foreground_cli_check(&seated(), CLI, "codex"), Ok(()));
}

#[test]
fn foreground_cli_check_python_messages() {
    let cases = [
        (
            seated().edit(CLI, |cli| cli.name = "node".into()),
            "Expected foreground codex CLI; observed 'node'.",
        ),
        (
            seated().edit(CLI, |cli| cli.app_server = true),
            "Expected foreground codex CLI; observed 'codex'.",
        ),
    ];
    for (probe, message) in cases {
        assert_eq!(
            foreground_cli_check(&probe, CLI, "codex"),
            Err(CliRefusal::Mismatch(message.into()))
        );
    }
}

#[test]
fn single_candidate_requires_exactly_one() {
    assert_eq!(single_candidate::<u8>(vec![]), None);
    assert_eq!(single_candidate(vec![7u8]), Some(7));
    assert_eq!(single_candidate(vec![7u8, 8]), None);
}
