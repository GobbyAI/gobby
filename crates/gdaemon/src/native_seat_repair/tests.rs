use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::process_identity::table::{EnvironmentMatch, TerminalFacts};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};
use gobby_sessions::hook_rows::HookRows;
use gobby_terminals::native_seat::{ProbeError, SEAT_KEYS};
use gobby_terminals::{
    WorkspaceEventScope, WorkspaceOpError, WorkspaceReadPorts, WorkspaceReadSelection,
    WorkspaceReadSnapshot,
};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{
    check_test_hub, database_url_for_tests, database_url_with_env,
};
use gobby_workflows::engine::driver::PassProject;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use self::window_linking::Logs;
use super::*;
use crate::hook_preparation::HookPreparationOwner;

#[path = "window_code_tests.rs"]
mod window_linking;

const SESSION: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const USER: Uuid = Uuid::from_u128(4);
const TERMINAL: Uuid = Uuid::from_u128(5);
const OTHER_TERMINAL: Uuid = Uuid::from_u128(6);
const OTHER_MACHINE: Uuid = Uuid::from_u128(7);
const OTHER_PROJECT: Uuid = Uuid::from_u128(8);
const AGENT_RUN: Uuid = Uuid::from_u128(9);
const HOLDER: Uuid = Uuid::from_u128(10);
const COMPETITOR: Uuid = Uuid::from_u128(11);
const ABSENT_TERMINAL: Uuid = Uuid::from_u128(12);
const WORKSPACE: Uuid = Uuid::from_u128(13);
const TAB: Uuid = Uuid::from_u128(14);
const PANE: Uuid = Uuid::from_u128(15);

const CLI: u32 = 100;
const SHELL: u32 = 50;
const OTHER_SHELL: u32 = 51;
const HOLDER_PID: u32 = 300;
const CLI_START: f64 = 2_000.0;
const SHELL_START: f64 = 1_000.0;
const HOLDER_START: f64 = 3_000.0;
const TTY: &str = "/dev/ttys001";
const EPOCH: &str = "epoch-1";

// ---------- probe ----------

#[derive(Clone)]
struct FakeProcess {
    start: Result<f64, ProbeError>,
    name: String,
    env: Option<HashMap<String, String>>,
    ancestors: Vec<u32>,
    facts: Result<TerminalFacts, ProbeError>,
}

/// A scripted process table that logs every probe call.
#[derive(Default)]
struct ScriptedProbe {
    processes: Mutex<HashMap<u32, FakeProcess>>,
    calls: Mutex<Vec<String>>,
}

impl ScriptedProbe {
    fn read<T>(
        &self,
        call: String,
        pid: u32,
        read: impl FnOnce(&FakeProcess) -> T,
    ) -> Result<T, ProbeError> {
        self.calls.lock().unwrap().push(call);
        let processes = self.processes.lock().unwrap();
        processes.get(&pid).map(read).ok_or(ProbeError::Gone)
    }

    fn edit(&self, pid: u32, change: impl FnOnce(&mut FakeProcess)) {
        let mut processes = self.processes.lock().unwrap();
        change(processes.get_mut(&pid).expect("fixture pid"));
    }

    fn insert(&self, pid: u32, process: FakeProcess) {
        self.processes.lock().unwrap().insert(pid, process);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl SeatProbe for ScriptedProbe {
    fn start_time(&self, pid: u32) -> Result<f64, ProbeError> {
        self.read(format!("start_time {pid}"), pid, |process| process.start)?
    }

    fn name(&self, pid: u32) -> Result<String, ProbeError> {
        self.read(format!("name {pid}"), pid, |process| process.name.clone())
    }

    fn argv_has(&self, pid: u32, _argument: &str) -> Result<bool, ProbeError> {
        self.read(format!("cmdline {pid}"), pid, |_| false)
    }

    fn environment_match(&self, pid: u32, name: &str, expected: &str) -> EnvironmentMatch {
        let env = self.read(format!("env {pid} {name}={expected}"), pid, |process| {
            process.env.clone()
        });
        match env {
            Err(_) => EnvironmentMatch::Gone,
            Ok(None) => EnvironmentMatch::Unreadable,
            Ok(Some(env)) if env.get(name).map(String::as_str) == Some(expected) => {
                EnvironmentMatch::Match
            }
            Ok(Some(_)) => EnvironmentMatch::Different,
        }
    }

    fn environment_value(&self, pid: u32, name: &str) -> Result<Option<String>, ProbeError> {
        let env = self.read(format!("env_value {pid} {name}"), pid, |process| {
            process.env.clone()
        })?;
        Ok(env.ok_or(ProbeError::Unreadable)?.get(name).cloned())
    }

    fn ancestors(&self, pid: u32) -> Result<Vec<u32>, ProbeError> {
        self.read(format!("ancestors {pid}"), pid, |process| {
            process.ancestors.clone()
        })
    }

    fn terminal_facts(&self, pid: u32) -> Result<TerminalFacts, ProbeError> {
        self.read(format!("terminal_facts {pid}"), pid, |process| {
            process.facts.clone()
        })?
    }
}

fn facts(pgid: u32, foreground: Option<u32>, tty: &str) -> TerminalFacts {
    TerminalFacts {
        pgid,
        foreground_group: foreground,
        tty: Some(tty.to_owned()),
    }
}

/// A codex CLI in the foreground of TERMINAL's shell, and an idle shell for OTHER_TERMINAL.
fn seated_probe() -> Arc<ScriptedProbe> {
    let probe = ScriptedProbe::default();
    let env = HashMap::from([
        ("GOBBY_TERMINAL_ID".to_owned(), TERMINAL.to_string()),
        ("GOBBY_PANE_REF".to_owned(), "pane-1".to_owned()),
    ]);
    probe.insert(
        CLI,
        FakeProcess {
            start: Ok(CLI_START),
            name: "codex".into(),
            env: Some(env),
            ancestors: vec![60, SHELL, 1],
            facts: Ok(facts(CLI, Some(CLI), TTY)),
        },
    );
    for (pid, tty) in [(SHELL, TTY), (OTHER_SHELL, "/dev/ttys009")] {
        probe.insert(
            pid,
            FakeProcess {
                start: Ok(SHELL_START + 0.2),
                name: "zsh".into(),
                env: Some(HashMap::new()),
                ancestors: vec![1],
                facts: Ok(facts(pid, Some(CLI), tty)),
            },
        );
    }
    Arc::new(probe)
}

// ---------- database fixture ----------

fn recorded_context() -> Value {
    json!({"parent_pid": CLI, "parent_create_time": CLI_START + 0.5, "keep": true})
}

fn saved_seat_context() -> Value {
    let mut context = recorded_context();
    context["gobby_terminal_id"] = json!(TERMINAL);
    context["gobby_host_epoch"] = json!(EPOCH);
    context
}

struct Fixture {
    pool: Arc<Pool>,
    probe: Arc<ScriptedProbe>,
}

impl Fixture {
    fn repair(&self) -> NativeSeatRepair {
        self.repair_on(MACHINE)
    }

    fn repair_on(&self, machine: Uuid) -> NativeSeatRepair {
        NativeSeatRepair::new(
            self.pool.clone(),
            machine,
            Arc::new(|_| {}),
            self.probe.clone(),
        )
    }

    async fn session(&self) -> anyhow::Result<SessionRow> {
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&self.pool, &status, None, MACHINE);
        Ok(rows.get(SESSION).await?.expect("fixture session"))
    }

    /// Terminal binding columns and timestamps, and the session's context and timestamp.
    async fn snapshot(&self) -> anyhow::Result<Value> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT json_build_object(
                    'session_id', t.session_id, 'last_bound', t.last_bound_session_id,
                    'terminal_updated', t.updated_at, 'context', s.terminal_context,
                    'session_updated', s.updated_at)
                 FROM terminals t CROSS JOIN sessions s WHERE t.id = $1 AND s.id = $2",
                &[&TERMINAL, &SESSION],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    async fn binding(&self) -> anyhow::Result<(Option<Uuid>, Option<Uuid>, Map<String, Value>)> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT t.session_id, t.last_bound_session_id, s.terminal_context
                 FROM terminals t CROSS JOIN sessions s WHERE t.id = $1 AND s.id = $2",
                &[&TERMINAL, &SESSION],
            )
            .await?;
        let context: Value = row.try_get(2)?;
        Ok((
            row.try_get(0)?,
            row.try_get(1)?,
            context.as_object().cloned().unwrap_or_default(),
        ))
    }
}

/// Run `test` against a migrated run database holding SESSION and a live native TERMINAL.
fn with_fixture(
    setup: &str,
    test: impl AsyncFnOnce(Fixture) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    with_pool_fixture(setup, |pool| pool, test)
}

/// `with_fixture` over the pool that `prepare` returns.
fn with_pool_fixture(
    setup: &str,
    prepare: impl FnOnce(Pool) -> Pool,
    test: impl AsyncFnOnce(Fixture) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{USER}', 'owner@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ('{MACHINE}', 'fixture', '{USER}'), ('{OTHER_MACHINE}', 'other', '{USER}');
         INSERT INTO projects (id, name)
         VALUES ('{PROJECT}', 'fixture'), ('{OTHER_PROJECT}', 'other');"
    ))?;
    client.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                               status, session_type, terminal_context)
         VALUES ($1, 'thread', $2, 'codex', $3, 9, 'active', 'terminal', $4)",
        &[&SESSION, &MACHINE, &PROJECT, &recorded_context()],
    )?;
    client.batch_execute(&format!(
        "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt)
         VALUES ('{AGENT_RUN}', '{SESSION}', '{MACHINE}', 'codex', 'fixture');
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, locator, locator_key, host_epoch, process)
         VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'fixture', '{MACHINE}', '{PROJECT}',
                 '{{\"host_terminal_id\": \"slot-1\"}}', 'native:{EPOCH}:slot-1',
                 '{EPOCH}', '{{\"pgid\": {SHELL}, \"start_time\": {SHELL_START}}}');"
    ))?;
    client.batch_execute(setup)?;
    drop(client);
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-test-native-seat-repair".into(),
                    acquire_timeout: Duration::from_secs(10),
                },
            )?;
            test(Fixture {
                pool: Arc::new(prepare(pool)),
                probe: seated_probe(),
            })
            .await
        });
    database.teardown()?;
    result
}

fn bound(previous: Option<Uuid>) -> RepairOutcome {
    RepairOutcome::Bound {
        terminal: TERMINAL,
        path: RepairPath::Scanned,
        previous,
    }
}

/// Open panes besides TERMINAL: SESSION's own, one of SESSION that an agent run owns, HOLDER's.
const OPEN_PANES: [(Uuid, Uuid, Option<Uuid>); 3] = [
    (Uuid::from_u128(20), SESSION, None),
    (Uuid::from_u128(21), SESSION, Some(AGENT_RUN)),
    (Uuid::from_u128(22), HOLDER, None),
];

impl Fixture {
    /// Adds [`OPEN_PANES`]. The session HOLDER must exist.
    async fn add_open_panes(&self) -> anyhow::Result<()> {
        let client = self.pool.get().await?;
        for (pane, holder, run) in OPEN_PANES {
            client
                .execute(
                    "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                            project_id, locator, locator_key, host_epoch,
                                            session_id, agent_run_id)
                     VALUES ($1, 'native', 'gobby', 'live', $1::uuid::text, $2, $3, '{}',
                             $1::uuid::text, 'epoch-2', $4, $5)",
                    &[&pane, &MACHINE, &PROJECT, &holder, &run],
                )
                .await?;
        }
        Ok(())
    }

    /// The holder of TERMINAL and of each of [`OPEN_PANES`], in that order.
    async fn holders(&self) -> anyhow::Result<Vec<Option<Uuid>>> {
        let rows = self
            .pool
            .get()
            .await?
            .query("SELECT session_id FROM terminals ORDER BY id", &[])
            .await?;
        rows.iter().map(|row| Ok(row.try_get(0)?)).collect()
    }
}

/// A before-lock hook that runs `sql` on its own connection.
fn change_before_lock(pool: &Arc<Pool>, sql: String) -> BeforeLock {
    let pool = pool.clone();
    Box::new(move || -> BoxFut<'static, ()> {
        let pool = pool.clone();
        let sql = sql.clone();
        Box::pin(async move {
            let client = pool.get().await.expect("hook connection");
            client.batch_execute(&sql).await.expect("hook change");
        })
    })
}

// ---------- rows ----------

#[test]
fn repair_refuses_preconditions() -> anyhow::Result<()> {
    let cases: [(&str, &str, Uuid); 3] = [
        (
            "non-terminal session",
            "UPDATE sessions SET session_type = 'web_chat'",
            MACHINE,
        ),
        ("foreign machine", "", OTHER_MACHINE),
        (
            "non-owner status",
            "UPDATE sessions SET status = 'expired'",
            MACHINE,
        ),
    ];
    for (case, setup, machine) in cases {
        with_fixture(setup, async |fixture| {
            let session = fixture.session().await?;
            let outcome = fixture.repair_on(machine).outcome(&session).await?;
            assert_eq!(
                outcome,
                RepairOutcome::Refused(Refusal::Precondition),
                "{case}"
            );
            assert_eq!(fixture.probe.calls(), Vec::<String>::new(), "{case}");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn repair_fast_path_verifies_saved_seat() -> anyhow::Result<()> {
    let setup = format!(
        "UPDATE sessions SET terminal_context = '{}';
         UPDATE terminals SET session_id = '{SESSION}', last_bound_session_id = '{SESSION}';
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, locator, locator_key, host_epoch, process)
         VALUES ('{OTHER_TERMINAL}', 'native', 'gobby', 'live', 'other', '{MACHINE}',
                 '{PROJECT}', '{{\"host_terminal_id\": \"slot-2\"}}', 'native:{EPOCH}:slot-2',
                 '{EPOCH}', '{{\"pgid\": {OTHER_SHELL}, \"start_time\": {SHELL_START}}}');",
        saved_seat_context()
    );
    with_fixture(&setup, async |fixture| {
        let before = fixture.snapshot().await?;
        let session = fixture.session().await?;
        let outcome = fixture.repair().outcome(&session).await?;
        assert_eq!(
            outcome,
            RepairOutcome::Bound {
                terminal: TERMINAL,
                path: RepairPath::Fast,
                previous: None
            }
        );
        let calls = fixture.probe.calls();
        let stored = format!("env {CLI} GOBBY_TERMINAL_ID={TERMINAL}");
        assert_eq!(calls.iter().filter(|call| **call == stored).count(), 1);
        assert!(
            !calls
                .iter()
                .any(|call| call.contains(&OTHER_TERMINAL.to_string()))
        );
        assert!(
            !calls
                .iter()
                .any(|call| call.contains(&format!(" {OTHER_SHELL}")))
        );
        assert_eq!(fixture.snapshot().await?, before);
        Ok(())
    })
}

/// Runs the seat repair of one hook of the fixture's session.
async fn repair_on_hook(
    fixture: &Fixture,
    source: SessionSource,
    event_type: HookEventType,
) -> anyhow::Result<()> {
    let row = fixture.session().await?;
    let machine = MACHINE.to_string();
    let mut event = HookEvent {
        event_type,
        session_id: row.external_id.clone(),
        source,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Default::default(),
        machine_id: Some(machine.clone()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_string()),
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    };
    let binding = bind_lookup_row(
        &mut event,
        EpochScope::Local,
        &machine,
        Some(BindingRow {
            id: row.id.to_string(),
            machine_id: Some(machine.clone()),
            project_id: row.project_id.to_string(),
            source: row.source,
            external_id: row.external_id,
            session_type: row.session_type,
            terminal_context: row.terminal_context,
        }),
        BindingOrigin::Ordinary,
    )
    .expect("fixture is a local terminal session");
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(&fixture.pool, &status, None, MACHINE);
    let coordinator = SessionCoordinator::default();
    let preparation = HookPreparationOwner::new(
        &fixture.pool,
        &rows,
        &coordinator,
        MACHINE,
        PassProject::Project(PROJECT),
    );
    preparation
        .repair_terminal_seat(event.event_type, &binding, Some(&fixture.repair()), None)
        .await?;
    Ok(())
}

/// The logged lines about a refused seat repair.
fn refusal_lines(logs: &Logs) -> Vec<String> {
    logs.text()
        .lines()
        .filter(|line| line.contains("seat repair refused"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn refused_repair_on_a_prompt_logs_session_and_reason() -> anyhow::Result<()> {
    for (source, setup, foreground) in [
        (
            SessionSource::Claude,
            "UPDATE sessions SET source = 'claude'",
            "codex",
        ),
        (SessionSource::Codex, "", "claude"),
    ] {
        with_fixture(setup, async |fixture| {
            fixture.probe.edit(CLI, |cli| cli.name = foreground.into());
            let (logs, _guard) = Logs::capture();
            repair_on_hook(&fixture, source, HookEventType::BeforeAgent).await?;

            let lines = refusal_lines(&logs);
            assert_eq!(lines.len(), 1, "{setup}: {lines:?}");
            let line = &lines[0];
            // The daemon's log files keep an INFO line only under a gobby target.
            assert!(line.contains("INFO gobby.hooks: "), "{line}");
            assert!(line.contains(&SESSION.to_string()), "{line}");
            assert!(line.contains("CliMismatch"), "{line}");
            assert_eq!(fixture.binding().await?.0, None, "{line}");
            Ok(())
        })?;
    }
    Ok(())
}

/// Codex repairs on every hook, so only its prompt may log.
#[test]
fn refused_repair_off_a_prompt_and_a_bound_seat_log_nothing() -> anyhow::Result<()> {
    with_fixture("", async |fixture| {
        let (logs, _guard) = Logs::capture();
        fixture.probe.edit(CLI, |cli| cli.name = "claude".into());
        repair_on_hook(&fixture, SessionSource::Codex, HookEventType::AfterTool).await?;
        assert_eq!(refusal_lines(&logs), Vec::<String>::new(), "tool hook");
        assert_eq!(fixture.binding().await?.0, None);

        fixture.probe.edit(CLI, |cli| cli.name = "codex".into());
        repair_on_hook(&fixture, SessionSource::Codex, HookEventType::BeforeAgent).await?;
        assert_eq!(refusal_lines(&logs), Vec::<String>::new(), "bound seat");
        assert_eq!(fixture.binding().await?.0, Some(SESSION));
        Ok(())
    })
}

#[test]
fn local_claude_prompt_repairs_missing_native_terminal_binding() -> anyhow::Result<()> {
    with_fixture("UPDATE sessions SET source = 'claude'", async |fixture| {
        fixture.probe.edit(CLI, |cli| cli.name = "claude".into());
        let (original_holder, _, original_context) = fixture.binding().await?;
        assert_eq!(original_holder, None);
        assert!(!original_context.contains_key("gobby_terminal_id"));

        repair_on_hook(&fixture, SessionSource::Claude, HookEventType::BeforeAgent).await?;

        let (holder, last_bound, context) = fixture.binding().await?;
        assert_eq!((holder, last_bound), (Some(SESSION), Some(SESSION)));
        assert_eq!(context["gobby_terminal_id"], json!(TERMINAL));
        assert_eq!(context["parent_name"], json!("claude"));
        Ok(())
    })
}

#[test]
fn repair_binds_unique_candidate() -> anyhow::Result<()> {
    with_fixture("", async |fixture| {
        let session = fixture.session().await?;
        assert_eq!(fixture.repair().outcome(&session).await?, bound(None));
        let (holder, last_bound, context) = fixture.binding().await?;
        assert_eq!((holder, last_bound), (Some(SESSION), Some(SESSION)));
        let expected = json!({
            "parent_pid": CLI,
            "parent_create_time": CLI_START,
            "parent_name": "codex",
            "tty": TTY,
            "gobby_terminal_id": TERMINAL.to_string(),
            "gobby_pane_ref": "pane-1",
            "gobby_host_epoch": EPOCH,
        });
        for key in SEAT_KEYS {
            assert_eq!(context.get(key), expected.get(key), "{key}");
        }
        assert_eq!(context.get("keep"), Some(&json!(true)));
        Ok(())
    })
}

#[test]
fn repair_loses_write_authority_after_foreground_proof_without_binding() -> anyhow::Result<()> {
    for revoked in [false, true] {
        with_fixture(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('fixture-repair', 1, 'fixture')",
            async |fixture| {
                fixture
                    .pool
                    .rebind_fence(WriteFence::new("fixture-repair", 1));
                let session = fixture.session().await?;
                let before = fixture.snapshot().await?;
                let mut repair = fixture.repair();
                repair.before_lock = Some(if revoked {
                    let pool = Arc::clone(&fixture.pool);
                    Box::new(move || {
                        pool.revoke_fence();
                        Box::pin(async {})
                    })
                } else {
                    change_before_lock(
                        &fixture.pool,
                        "UPDATE deployment_runtime SET fencing_epoch = 2".to_owned(),
                    )
                });
                let result = repair.outcome(&session).await;
                assert!(result.is_err(), "revoked={revoked}: {result:?}");
                assert_eq!(fixture.snapshot().await?, before, "revoked={revoked}");
                Ok(())
            },
        )?;
    }
    Ok(())
}

#[test]
fn repair_refuses_without_unique_candidate() -> anyhow::Result<()> {
    let cases = [
        ("env names no live row", ""),
        (
            "env names an ineligible row",
            "UPDATE terminals SET agent_run_id = '00000000-0000-0000-0000-000000000009'",
        ),
    ];
    for (case, setup) in cases {
        with_fixture(setup, async |fixture| {
            if case == "env names no live row" {
                fixture.probe.edit(CLI, |cli| {
                    if let Some(env) = cli.env.as_mut() {
                        env.insert("GOBBY_TERMINAL_ID".into(), ABSENT_TERMINAL.to_string());
                    }
                });
            }
            let before = fixture.snapshot().await?;
            let session = fixture.session().await?;
            let outcome = fixture.repair().outcome(&session).await?;
            assert_eq!(
                outcome,
                RepairOutcome::Refused(Refusal::NoUniqueCandidate),
                "{case}"
            );
            assert_eq!(fixture.snapshot().await?, before, "{case}");
            Ok(())
        })?;
    }
    Ok(())
}

/// Run the repair with `change` applied between the scan and the locks; expect `refusal`
/// and no write.
fn refuses_after_change(
    case: &str,
    change: impl Fn(&Fixture) -> BeforeLock,
    refusal: Refusal,
) -> anyhow::Result<()> {
    with_fixture("", async |fixture| {
        let session = fixture.session().await?;
        let repair = fixture.repair().with_before_lock(change(&fixture));
        let outcome = repair.outcome(&session).await?;
        assert_eq!(outcome, RepairOutcome::Refused(refusal), "{case}");
        let (holder, last_bound, context) = fixture.binding().await?;
        assert_eq!((holder, last_bound), (None, None), "{case}");
        for key in [
            "parent_name",
            "tty",
            "gobby_terminal_id",
            "gobby_pane_ref",
            "gobby_host_epoch",
        ] {
            assert!(!context.contains_key(key), "{case}: {key}");
        }
        Ok(())
    })
}

#[test]
fn repair_rechecks_session_under_lock() -> anyhow::Result<()> {
    let cases = [
        (
            "context changed",
            "UPDATE sessions SET terminal_context = terminal_context || '{\"moved\": 1}'",
        ),
        (
            "session type changed",
            "UPDATE sessions SET session_type = 'web_chat'",
        ),
    ];
    for (case, sql) in cases {
        refuses_after_change(
            case,
            |fixture| change_before_lock(&fixture.pool, sql.to_owned()),
            Refusal::SessionChanged,
        )?;
    }
    Ok(())
}

#[test]
fn repair_rechecks_terminal_eligibility_under_lock() -> anyhow::Result<()> {
    let cases = [
        (
            "state not live",
            "UPDATE terminals SET state = 'exited'".to_owned(),
        ),
        (
            "agent run set",
            format!("UPDATE terminals SET agent_run_id = '{AGENT_RUN}'"),
        ),
        (
            "epoch changed",
            "UPDATE terminals SET host_epoch = 'epoch-2'".to_owned(),
        ),
    ];
    for (case, sql) in cases {
        refuses_after_change(
            case,
            |fixture| change_before_lock(&fixture.pool, sql.clone()),
            Refusal::TerminalChanged,
        )?;
    }
    Ok(())
}

#[test]
fn repair_reruns_os_proof_under_lock() -> anyhow::Result<()> {
    type Flip = fn(&ScriptedProbe);
    let cases: [(&str, Flip); 2] = [
        ("tty flipped", |probe| {
            probe.edit(SHELL, |shell| {
                shell.facts = Ok(facts(SHELL, Some(CLI), "/dev/ttys002"))
            });
        }),
        ("foreground flipped", |probe| {
            probe.edit(CLI, |cli| cli.facts = Ok(facts(CLI, Some(77), TTY)));
        }),
    ];
    for (case, flip) in cases {
        refuses_after_change(
            case,
            |fixture| {
                let probe = fixture.probe.clone();
                Box::new(move || -> BoxFut<'static, ()> {
                    flip(&probe);
                    Box::pin(async {})
                })
            },
            Refusal::PostLockProof,
        )?;
    }
    Ok(())
}

fn competitor(project: Uuid, create_time: &str) -> String {
    format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                               status, session_type, terminal_context)
         VALUES ('{COMPETITOR}', 'rival', '{MACHINE}', 'codex', '{project}', 10, 'active',
                 'terminal', '{{\"parent_pid\": {CLI}, \"parent_create_time\": {create_time}}}');"
    )
}

#[test]
fn repair_refuses_competing_claim() -> anyhow::Result<()> {
    let within = (CLI_START + 0.5).to_string();
    let cases = [
        (
            "within one second",
            competitor(PROJECT, &within),
            Refusal::Competitor,
        ),
        (
            "unparsable",
            competitor(PROJECT, "\"soon\""),
            Refusal::CompetitorUnverifiable,
        ),
        (
            "non-finite",
            competitor(PROJECT, "\"inf\""),
            Refusal::CompetitorUnverifiable,
        ),
        (
            "other project",
            competitor(OTHER_PROJECT, &within),
            Refusal::Competitor,
        ),
    ];
    for (case, setup, refusal) in cases {
        with_fixture(&setup, async |fixture| {
            let session = fixture.session().await?;
            let outcome = fixture.repair().outcome(&session).await?;
            assert_eq!(outcome, RepairOutcome::Refused(refusal), "{case}");
            let (holder, _, _) = fixture.binding().await?;
            assert_eq!(holder, None, "{case}");
            Ok(())
        })?;
    }
    let apart = competitor(PROJECT, &(CLI_START + 5.0).to_string());
    with_fixture(&apart, async |fixture| {
        let session = fixture.session().await?;
        assert_eq!(fixture.repair().outcome(&session).await?, bound(None));
        Ok(())
    })
}

fn holder(status: &str) -> String {
    format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                               status, session_type, terminal_context)
         VALUES ('{HOLDER}', 'holder', '{MACHINE}', 'codex', '{PROJECT}', 11, '{status}',
                 'terminal', '{{\"parent_pid\": {HOLDER_PID}, \"parent_create_time\": {HOLDER_START}}}');
         UPDATE terminals SET session_id = '{HOLDER}', last_bound_session_id = '{HOLDER}';"
    )
}

#[test]
fn repair_respects_holder() -> anyhow::Result<()> {
    let live = |start: Result<f64, ProbeError>| {
        move |probe: &ScriptedProbe| {
            probe.insert(
                HOLDER_PID,
                FakeProcess {
                    start,
                    name: "codex".into(),
                    env: None,
                    ancestors: vec![1],
                    facts: Err(ProbeError::Unreadable),
                },
            );
        }
    };
    type Seed = Box<dyn Fn(&ScriptedProbe)>;
    let cases: Vec<(&str, &str, Seed, RepairOutcome)> = vec![
        (
            "live holder, matching identity",
            "active",
            Box::new(live(Ok(HOLDER_START + 0.2))),
            RepairOutcome::Refused(Refusal::LiveHolder),
        ),
        (
            "holder probe unreadable",
            "active",
            Box::new(live(Err(ProbeError::Unreadable))),
            RepairOutcome::Refused(Refusal::HolderUnverifiable),
        ),
        (
            "holder process gone",
            "active",
            Box::new(|_: &ScriptedProbe| {}),
            bound(Some(HOLDER)),
        ),
        (
            "holder pid reused",
            "active",
            Box::new(live(Ok(HOLDER_START + 5.0))),
            bound(Some(HOLDER)),
        ),
        (
            "holder expired",
            "expired",
            Box::new(|_: &ScriptedProbe| {}),
            bound(Some(HOLDER)),
        ),
    ];
    for (case, status, seed, expected) in cases {
        with_fixture(&holder(status), async |fixture| {
            seed(&fixture.probe);
            let session = fixture.session().await?;
            let outcome = fixture.repair().outcome(&session).await?;
            assert_eq!(outcome, expected, "{case}");
            let (bound_to, last_bound, _) = fixture.binding().await?;
            let unchanged = (Some(HOLDER), Some(HOLDER));
            if matches!(expected, RepairOutcome::Refused(_)) {
                assert_eq!((bound_to, last_bound), unchanged, "{case}");
            } else {
                assert_eq!(
                    (bound_to, last_bound),
                    (Some(SESSION), Some(SESSION)),
                    "{case}"
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Records each pane the label announcement asks for; it reads no row, so nothing publishes.
struct AnnouncedPanes(mpsc::UnboundedSender<Uuid>);

impl WorkspaceReadPorts for AnnouncedPanes {
    fn publish(&self, _: &str, _: WorkspaceEventScope<'_>, _: Value) {}

    fn read(
        &self,
        _: WorkspaceReadSelection,
        _: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
        panic!("a label announcement reads no snapshot")
    }

    fn pane(&self, pane: Uuid) -> BoxFut<'_, Result<Option<(String, Value)>, WorkspaceOpError>> {
        self.0
            .send(pane)
            .expect("the test reads every announcement");
        Box::pin(async { Ok(None) })
    }
}

/// A rebind away from an expired holder clears the label on the holder's pane and announces
/// that pane once, after the commit (`storage/terminals.py:468`). A repair that finds the
/// seat already bound clears nothing and announces nothing.
#[test]
fn repair_rebind_announces_the_holders_cleared_label() -> anyhow::Result<()> {
    let setup = format!(
        "{}
         INSERT INTO workspaces (id, machine_id, ref, name)
           VALUES ('{WORKSPACE}', '{MACHINE}', 0, 'labels');
         INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
           VALUES ('{TAB}', '{WORKSPACE}', 0, '{PROJECT}', 0,
                   '{{\"kind\": \"pane\", \"pane_id\": \"{PANE}\"}}'::jsonb);
         INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label)
           VALUES ('{PANE}', '{TAB}', 0, '{TERMINAL}', true, 'holder label');",
        holder("expired")
    );
    with_fixture(&setup, async |fixture| {
        let (asked, mut announced) = mpsc::unbounded_channel();
        let repair = fixture
            .repair()
            .announcing_labels(Arc::new(WorkspaceRead::new(Arc::new(AnnouncedPanes(
                asked,
            )))));
        let session = fixture.session().await?;
        assert_eq!(repair.outcome(&session).await?, bound(Some(HOLDER)));
        let first = tokio::time::timeout(Duration::from_secs(5), announced.recv()).await;
        assert_eq!(
            first.ok().flatten(),
            Some(PANE),
            "the rebind announces the pane whose label it cleared"
        );

        let session = fixture.session().await?;
        repair.outcome(&session).await?;
        tokio::task::yield_now().await;
        assert!(
            announced.try_recv().is_err(),
            "a seat already bound clears no label"
        );
        Ok(())
    })
}

/// The repair proves the seat, so it also releases the session's other open pane. A pane an
/// agent run owns and another session's pane keep their holders.
#[test]
fn repair_releases_the_sessions_other_open_pane() -> anyhow::Result<()> {
    let setup = format!(
        "{}
         UPDATE terminals SET session_id = NULL, last_bound_session_id = NULL;",
        holder("active")
    );
    with_fixture(&setup, async |fixture| {
        fixture.add_open_panes().await?;
        let session = fixture.session().await?;
        assert_eq!(fixture.repair().outcome(&session).await?, bound(None));
        assert_eq!(
            fixture.holders().await?,
            [Some(SESSION), None, Some(SESSION), Some(HOLDER)]
        );
        Ok(())
    })
}

#[test]
fn repair_rolls_back_bind_when_backfill_fails() -> anyhow::Result<()> {
    // A sequence advance survives the rollback, so it witnesses that the backfill ran and
    // that it saw this transaction's terminal bind.
    let setup = format!(
        "CREATE SEQUENCE backfill_reached;
         CREATE FUNCTION refuse_context() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN
              IF EXISTS (SELECT 1 FROM terminals
                         WHERE id = '{TERMINAL}' AND session_id = NEW.id) THEN
                PERFORM nextval('backfill_reached');
              END IF;
              RAISE EXCEPTION 'fixture backfill failure';
            END $$;
         CREATE TRIGGER refuse_context BEFORE UPDATE OF terminal_context ON sessions
         FOR EACH ROW EXECUTE FUNCTION refuse_context();"
    );
    with_fixture(&setup, async |fixture| {
        let reached = async || -> anyhow::Result<i64> {
            let row = fixture
                .pool
                .get()
                .await?
                .query_one(
                    "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM backfill_reached",
                    &[],
                )
                .await?;
            Ok(row.try_get(0)?)
        };
        let before = fixture.snapshot().await?;
        let session = fixture.session().await?;
        let error = fixture
            .repair()
            .outcome(&session)
            .await
            .expect_err("a backfill failure is an error, not a refusal");
        assert_eq!(error.class(), DomainErrorClass::Internal);
        assert_eq!(reached().await?, 1, "the backfill saw the bind");
        assert!(fixture.repair().repair(&session).await.is_err());
        assert_eq!(
            reached().await?,
            2,
            "the trait path reached the backfill too"
        );
        assert_eq!(fixture.snapshot().await?, before);
        Ok(())
    })
}

#[test]
fn repair_trait_maps_refusals_to_ok() -> anyhow::Result<()> {
    let cases: [(&str, Uuid); 3] = [
        ("UPDATE sessions SET status = 'expired'", MACHINE),
        ("", OTHER_MACHINE),
        ("UPDATE terminals SET state = 'exited'", MACHINE),
    ];
    for (setup, machine) in cases {
        with_fixture(setup, async |fixture| {
            let session = fixture.session().await?;
            let repair = fixture.repair_on(machine);
            assert!(matches!(
                repair.outcome(&session).await?,
                RepairOutcome::Refused(_)
            ));
            assert!(repair.repair(&session).await.is_ok());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn repair_hub_rows_refuse_missing_hub_config() {
    assert!(database_url_with_env(&|_| None).is_err());
    let operator = "postgresql://gobby:gobby@127.0.0.1:5432/gobby";
    assert!(check_test_hub(Some(operator), &|_| None, None).is_err());
}
