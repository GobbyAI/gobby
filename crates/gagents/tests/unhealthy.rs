//! The health sweep over a machine's local runs, on a migrated database of its own with a
//! fake host, session-end port and process table.
//!
//! A row about a run that is left alone also seeds [`World::control`], a run that must end in
//! the same pass, so that it cannot pass by the sweep doing nothing.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::effects::EffectFailure;
use gobby_agents::runs::RunReadError;
use gobby_agents::unhealthy::process::{AgentProcess, ProcessIdentity, ProcessTable};
use gobby_agents::unhealthy::{DeadTerminal, Sweep, SweepPass, UnhealthyPorts, UnhealthySweep};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

#[path = "unhealthy/clean_exit.rs"]
mod clean_exit;
#[path = "unhealthy/intents.rs"]
mod intents;
#[path = "unhealthy/no_terminal.rs"]
mod no_terminal;
#[path = "unhealthy/release.rs"]
mod release;
#[path = "unhealthy/terminals.rs"]
mod terminals;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const OTHER_MACHINE: Uuid = Uuid::from_u128(202);
const PARENT: Uuid = Uuid::from_u128(301);
const DEPLOYMENT: &str = "0123456789abcdef";
const PROVIDER: &str = "fixture";
const OUTPUT: &str = "synthetic pane line";
const DIED: &str = "terminal session died unexpectedly";
const UNSETTLED: &str =
    "agent exited after its last turn completed, but its completion did not settle";
const TIMED_OUT: &str = "Agent exceeded 30s timeout";
/// The number of the control run, which no row uses for its own.
const CONTROL: u128 = 900;

fn fixture(test: impl AsyncFnOnce(&World<'_>)) {
    let url = database_url_for_tests().expect("isolated test hub URL");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("protected test hub");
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
    )
    .expect("isolated migrated fixture");
    let mut client = connect_readwrite_without_grant(database.url()).expect("seed connection");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
               ('50000000-0000-0000-0000-000000000001', 'unhealthy@example.test',
                'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('{MACHINE}', 'unhealthy', '50000000-0000-0000-0000-000000000001'),
               ('{OTHER_MACHINE}', 'unhealthy-other', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'unhealthy');
             INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{PARENT}', 'unhealthy-parent', '{MACHINE}', 'codex', '{PROJECT}', 1,
                'active');
             INSERT INTO deployment_runtime
               (deployment_token, fencing_epoch, grant_signing_secret) VALUES
               ('{DEPLOYMENT}', 1, 'synthetic');"
        ))
        .expect("fixture rows");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            // Three: a stop holding the run row, a rival holding or waiting for another, and
            // the connection that sees it wait.
            max_size: 3,
            application_name: "gobby-gdaemon-unhealthy-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("fixture pool")
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    let world = World {
        pool: &pool,
        panes: Mutex::default(),
        deaths: Mutex::default(),
        asked: Mutex::default(),
        processes: Processes {
            url: database.url().to_owned(),
            table: Mutex::default(),
            signals: Mutex::default(),
        },
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(test(&world));
}

/// What the host says about a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    Here,
    Gone,
    Silent,
}

/// A host terminal that records each capture and stop.
struct Pane {
    presence: Mutex<Presence>,
    /// `None` fails the capture.
    text: Mutex<Option<String>>,
    stop_refused: Mutex<bool>,
    effects: Mutex<Vec<&'static str>>,
    /// A rival's write, made once while the first capture runs.
    meanwhile: Mutex<Option<String>>,
    revoke_on_capture: bool,
}

impl Pane {
    fn new(presence: Presence) -> Self {
        Self {
            presence: Mutex::new(presence),
            text: Mutex::new(Some(OUTPUT.to_owned())),
            stop_refused: Mutex::new(false),
            effects: Mutex::default(),
            meanwhile: Mutex::default(),
            revoke_on_capture: false,
        }
    }

    fn showing(self, text: Option<&str>) -> Self {
        self.show(text);
        self
    }

    fn refusing_to_stop(self) -> Self {
        self.refuse_stop(true);
        self
    }

    fn meanwhile(self, statement: String) -> Self {
        *self.meanwhile.lock().expect("rival write") = Some(statement);
        self
    }

    fn set(&self, presence: Presence) {
        *self.presence.lock().expect("presence") = presence;
    }

    fn show(&self, text: Option<&str>) {
        *self.text.lock().expect("pane text") = text.map(str::to_owned);
    }

    fn refuse_stop(&self, refused: bool) {
        *self.stop_refused.lock().expect("stop refusal") = refused;
    }

    fn effects(&self) -> Vec<&'static str> {
        self.effects.lock().expect("effect recorder").clone()
    }

    fn stops(&self) -> usize {
        self.effects()
            .iter()
            .filter(|effect| **effect == "stop")
            .count()
    }
}

fn host_failure() -> EffectFailure {
    EffectFailure {
        code: "synthetic_host_failure".to_owned(),
        stage: None,
    }
}

struct HeldPane<'a> {
    pane: Arc<Pane>,
    pool: &'a Pool,
}

impl RunTerminal for HeldPane<'_> {
    fn present<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async move {
            match *self.pane.presence.lock().expect("presence") {
                Presence::Here => Ok(Held::Attempt(true)),
                Presence::Gone => Ok(Held::Attempt(false)),
                Presence::Silent => Err(host_failure()),
            }
        })
    }

    fn capture<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async move {
            self.pane
                .effects
                .lock()
                .expect("effect recorder")
                .push("capture");
            let rival = self.pane.meanwhile.lock().expect("rival write").take();
            if let Some(statement) = rival {
                execute(self.pool, &statement).await;
            }
            if self.pane.revoke_on_capture {
                self.pool.revoke_fence();
            }
            let text = self.pane.text.lock().expect("pane text").clone();
            let text = text.ok_or_else(host_failure)?;
            Ok(Held::Attempt(Some(CapturedOutput {
                text,
                truncated: false,
                dropped_bytes: None,
                total_bytes: None,
            })))
        })
    }

    fn stop<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
        _: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async move {
            self.pane
                .effects
                .lock()
                .expect("effect recorder")
                .push("stop");
            if *self.pane.stop_refused.lock().expect("stop refusal") {
                return Err(host_failure());
            }
            self.pane.set(Presence::Gone);
            Ok(Held::Attempt(StopOutcome::Confirmed))
        })
    }
}

/// What the session-end port answers for a run whose terminal died.
#[derive(Debug, Clone, Copy)]
enum Death {
    Ended(&'static str),
    /// The completion ends the run while the port answers.
    Completes,
    /// The completion leaves the run active, and a second question finds it unsettled.
    Stalls,
}

/// One process of the fake table.
#[derive(Debug, Clone, Copy)]
struct Process {
    identity: ProcessIdentity,
    ignores_sigterm: bool,
    /// Another process takes the pid over as soon as its identity has been read.
    replaced_after_read: bool,
}

impl Process {
    const fn new(identity: ProcessIdentity) -> Self {
        Self {
            identity,
            ignores_sigterm: false,
            replaced_after_read: false,
        }
    }

    const fn matched(started: f64) -> Self {
        Self::new(ProcessIdentity::Matched { started })
    }
}

/// A signal that was sent: the pid, whether it was forced, and the termination action that
/// was committed on the pid's run by then.
type Signal = (i32, bool, Option<String>);

struct Processes {
    url: String,
    table: Mutex<HashMap<i32, Process>>,
    signals: Mutex<Vec<Signal>>,
}

impl Processes {
    fn put(&self, pid: i32, process: Process) {
        self.table
            .lock()
            .expect("process table")
            .insert(pid, process);
    }

    fn signals(&self) -> Vec<Signal> {
        self.signals.lock().expect("signal recorder").clone()
    }

    /// Read on a connection and thread of its own, since a signal is sent from inside the
    /// test's runtime.
    fn committed_action(&self, pid: i32) -> Option<String> {
        let url = self.url.clone();
        std::thread::spawn(move || {
            connect_readwrite_without_grant(&url)
                .expect("signal observer connection")
                .query_one(
                    "SELECT pending_terminal_action FROM agent_runs WHERE pid = $1",
                    &[&pid],
                )
                .expect("the signalled run")
                .get(0)
        })
        .join()
        .expect("signal observer")
    }
}

impl ProcessTable for Processes {
    fn inspect(&self, process: &AgentProcess<'_>) -> ProcessIdentity {
        assert_eq!(process.provider, PROVIDER);
        let mut table = self.table.lock().expect("process table");
        let Some(found) = table.get_mut(&process.pid) else {
            return ProcessIdentity::Exited;
        };
        if process.session.is_none() {
            return ProcessIdentity::Unverifiable;
        }
        let identity = found.identity;
        if let (true, ProcessIdentity::Matched { started }) = (found.replaced_after_read, identity)
        {
            found.identity = ProcessIdentity::Matched {
                started: started + 1.0,
            };
        }
        identity
    }

    fn running(&self, pid: i32, started: f64) -> bool {
        match self.table.lock().expect("process table").get(&pid) {
            None => false,
            Some(found) => match found.identity {
                ProcessIdentity::Matched { started: holding } => holding == started,
                ProcessIdentity::Unverifiable => true,
                ProcessIdentity::Mismatched | ProcessIdentity::Exited => false,
            },
        }
    }

    fn signal(&self, process: &AgentProcess<'_>, started: f64, force: bool) -> bool {
        let pid = process.pid;
        let found = self.table.lock().expect("process table").get(&pid).copied();
        let Some(found) = found else {
            return false;
        };
        if process.session.is_none() || found.identity != (ProcessIdentity::Matched { started }) {
            return false;
        }
        let committed = self.committed_action(pid);
        self.signals
            .lock()
            .expect("signal recorder")
            .push((pid, force, committed));
        if force || !found.ignores_sigterm {
            self.table.lock().expect("process table").remove(&pid);
        }
        true
    }
}

struct World<'a> {
    pool: &'a Pool,
    /// By terminal.
    panes: Mutex<HashMap<Uuid, Arc<Pane>>>,
    /// By run. A run that is not here died unexpectedly.
    deaths: Mutex<HashMap<Uuid, Death>>,
    /// Every question put to the session-end port, with its `unsettled`.
    asked: Mutex<Vec<(Uuid, bool)>>,
    processes: Processes,
}

impl UnhealthyPorts for World<'_> {
    fn terminal(&self, run_id: Uuid, terminal_id: Uuid) -> Box<dyn RunTerminal + '_> {
        assert_eq!(terminal_id, terminal_of(run_id));
        let pane = self.panes.lock().expect("panes")[&terminal_id].clone();
        Box::new(HeldPane {
            pane,
            pool: self.pool,
        })
    }

    fn dead_terminal(
        &self,
        run_id: Uuid,
        unsettled: bool,
    ) -> BoxFut<'_, Result<DeadTerminal, RunReadError>> {
        Box::pin(async move {
            self.asked
                .lock()
                .expect("question recorder")
                .push((run_id, unsettled));
            let death = self.deaths.lock().expect("deaths").get(&run_id).copied();
            Ok(match death.unwrap_or(Death::Ended(DIED)) {
                Death::Ended(reason) => DeadTerminal::Ended(reason.to_owned()),
                Death::Stalls if unsettled => DeadTerminal::Ended(UNSETTLED.to_owned()),
                Death::Stalls => DeadTerminal::Completing,
                Death::Completes => {
                    execute(self.pool, &settle_run(run_id, "success")).await;
                    DeadTerminal::Completing
                }
            })
        })
    }
}

impl World<'_> {
    /// Seed run `n` with its child session, and answer the run's id.
    async fn run(&self, n: u128, seed: Seed) -> Uuid {
        let run = run_id(n);
        let client = self.pool.get().await.expect("seed connection");
        client
            .execute(
                "INSERT INTO agent_runs
                   (id, machine_id, parent_session_id, provider, prompt, status, pid,
                    started_at, timeout_seconds, resume_metadata_json, task_id)
                 VALUES ($1, $2, $3, $4, '', 'running', $5,
                    now() - $6::float8 * interval '1 second', $7, $8::text::jsonb, $9)",
                &[
                    &run,
                    &seed.machine,
                    &PARENT,
                    &PROVIDER,
                    &seed.pid,
                    &seed.age,
                    &seed.timeout,
                    &seed.metadata,
                    &seed.task,
                ],
            )
            .await
            .expect("seed run");
        let Some(messages) = seed.child_messages else {
            return run;
        };
        let child = child_of(run);
        let seq_num = i32::try_from(n).expect("small run number") + 10;
        client
            .execute(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status,
                    agent_run_id, message_count, created_at, updated_at)
                 VALUES ($1, $2, $3, 'codex', $4, $5, 'active', $6, $7,
                    '2026-12-01 00:00:00+00', '2026-12-02 00:00:00+00')",
                &[
                    &child,
                    &child.to_string(),
                    &seed.machine,
                    &PROJECT,
                    &seq_num,
                    &run,
                    &messages,
                ],
            )
            .await
            .expect("seed child");
        client
            .execute(
                "UPDATE agent_runs SET child_session_id = $1 WHERE id = $2",
                &[&child, &run],
            )
            .await
            .expect("bind child");
        run
    }

    /// Give a run a live terminal row behind `pane`.
    async fn terminal(&self, run: Uuid, pane: Pane) -> Arc<Pane> {
        let terminal = terminal_of(run);
        let client = self.pool.get().await.expect("terminal connection");
        client
            .execute(
                "INSERT INTO terminals
                   (id, backend, ownership, state, spawn_key, machine_id, project_id,
                    agent_run_id, locator, locator_key, host_epoch)
                 SELECT $1::text::uuid, 'native', 'gobby', 'live', 'spawn-' || $1::text,
                    machine_id, $3::uuid, id, '{\"synthetic\": true}', 'synthetic-' || $1::text,
                    'synthetic-epoch'
                 FROM agent_runs WHERE id = $2",
                &[&terminal.to_string(), &run, &PROJECT],
            )
            .await
            .expect("seed terminal");
        client
            .execute(
                "UPDATE agent_runs SET terminal_id = $1 WHERE id = $2",
                &[&terminal, &run],
            )
            .await
            .expect("bind terminal");
        let pane = Arc::new(pane);
        self.panes
            .lock()
            .expect("panes")
            .insert(terminal, pane.clone());
        pane
    }

    /// A run with a dead terminal and nothing to protect it.
    async fn control(&self) -> Uuid {
        let run = self.run(CONTROL, healthy()).await;
        self.terminal(run, Pane::new(Presence::Gone)).await;
        run
    }

    fn dies(&self, run: Uuid, death: Death) {
        self.deaths.lock().expect("deaths").insert(run, death);
    }

    fn asked(&self) -> Vec<(Uuid, bool)> {
        self.asked.lock().expect("question recorder").clone()
    }

    async fn pass(&self, sweep: &mut UnhealthySweep) -> SweepPass {
        self.pass_holding(sweep, &[]).await
    }

    /// Run one pass in which the given terminals are held: their spawn is still in doubt.
    /// The pass checked every terminal of the machine's active runs, as the daemon reads them.
    async fn pass_holding(&self, sweep: &mut UnhealthySweep, held: &[Uuid]) -> SweepPass {
        let checked = self.active_terminals().await;
        self.pass_checking(sweep, held, &checked).await
    }

    /// Run one pass that checked only `checked` and holds `held`.
    async fn pass_checking(
        &self,
        sweep: &mut UnhealthySweep,
        held: &[Uuid],
        checked: &[Uuid],
    ) -> SweepPass {
        let mut pass = sweep
            .pass(&Sweep {
                pool: self.pool,
                sessions: Arc::new(|_| {}),
                machine_id: MACHINE,
                ports: self,
                processes: &self.processes,
                held_terminals: held,
                checked_terminals: checked,
            })
            .await
            .expect("the pass");
        pass.ended.sort_unstable();
        pass
    }

    async fn stored(&self, run: Uuid) -> Stored {
        let client = self.pool.get().await.expect("read connection");
        let row = client
            .query_one(
                "SELECT status, error, terminal_reason, result, pending_terminal_action,
                        termination_requested_at
                 FROM agent_runs WHERE id = $1",
                &[&run],
            )
            .await
            .expect("stored run");
        Stored {
            status: row.get(0),
            error: row.get(1),
            terminal_reason: row.get(2),
            result: row.get(3),
            action: row.get(4),
            requested_at: row.get(5),
        }
    }

    async fn status(&self, run: Uuid) -> String {
        self.stored(run).await.status
    }

    /// The terminals of the machine's active runs: what the daemon reads before each pass.
    async fn active_terminals(&self) -> Vec<Uuid> {
        let client = self.pool.get().await.expect("read connection");
        client
            .query(
                "SELECT DISTINCT terminal_id FROM agent_runs
                 WHERE status IN ('pending', 'running') AND machine_id = $1
                   AND terminal_id IS NOT NULL",
                &[&MACHINE],
            )
            .await
            .expect("the active terminals")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    async fn terminal_state(&self, run: Uuid) -> String {
        let client = self.pool.get().await.expect("read connection");
        client
            .query_one(
                "SELECT state FROM terminals WHERE id = $1",
                &[&terminal_of(run)],
            )
            .await
            .expect("stored terminal")
            .get(0)
    }

    /// Run one pass while a rival holds the run's row lock. The rival makes its change once
    /// the pass waits for it. Answers whether the pass did wait.
    async fn pass_against(
        &self,
        sweep: &mut UnhealthySweep,
        run: Uuid,
        change: String,
    ) -> (SweepPass, bool) {
        let rival = self.pool.get().await.expect("rival connection");
        rival.batch_execute("BEGIN").await.expect("begin");
        rival
            .execute("SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE", &[&run])
            .await
            .expect("hold the run's lock");
        let settle = async {
            let mut waited = false;
            for _ in 0..500 {
                waited = rival
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                           WHERE NOT granted AND pg_backend_pid() = ANY (pg_blocking_pids(pid)))",
                        &[],
                    )
                    .await
                    .expect("lock waiters")
                    .get(0);
                if waited {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            rival
                .batch_execute(&format!("{change}; COMMIT"))
                .await
                .expect("change the run");
            waited
        };
        tokio::join!(self.pass(sweep), settle)
    }
}

#[derive(Debug)]
struct Stored {
    status: String,
    error: Option<String>,
    terminal_reason: Option<String>,
    result: Option<String>,
    action: Option<String>,
    requested_at: Option<SystemTime>,
}

struct Seed {
    machine: Uuid,
    pid: Option<i32>,
    /// Seconds since the run started.
    age: f64,
    timeout: Option<f32>,
    metadata: Option<&'static str>,
    task: Option<Uuid>,
    /// The child session's message count, or `None` for a run without a child.
    child_messages: Option<i32>,
}

/// A running local run with a child that has spoken, no process and no timeout.
fn healthy() -> Seed {
    Seed {
        machine: MACHINE,
        pid: None,
        age: 150.0,
        timeout: None,
        metadata: None,
        task: None,
        child_messages: Some(3),
    }
}

/// The same run, past a timeout of 30 seconds.
fn expired() -> Seed {
    Seed {
        timeout: Some(30.0),
        ..healthy()
    }
}

fn run_id(n: u128) -> Uuid {
    Uuid::from_u128(10_000 + n)
}

fn terminal_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 10_000)
}

fn child_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 20_000)
}

async fn execute(pool: &Pool, statement: &str) {
    pool.get()
        .await
        .expect("write connection")
        .batch_execute(statement)
        .await
        .expect("write");
}

/// Another writer's ending of the run.
fn settle_run(run: Uuid, status: &str) -> String {
    format!("UPDATE agent_runs SET status = '{status}', completed_at = now() WHERE id = '{run}'")
}

/// The sweep's own error for a run whose terminal showed `snapshot`.
fn with_snapshot(reason: &str, snapshot: &str) -> String {
    format!("{reason}\n\n--- Last terminal output ---\n{snapshot}")
}

/// The error an ending stores for `message` when the stop captured `tail`.
fn with_tail(message: &str, tail: &str) -> String {
    format!(
        "{message}\n\n--- Last 20 lines of terminal output ---\n{tail}\n\
         [full capture in agent_runs.result]"
    )
}

/// The whole stored error of a run whose terminal shows [`OUTPUT`].
fn ended_for(reason: &str) -> Option<String> {
    Some(with_tail(&with_snapshot(reason, OUTPUT), OUTPUT))
}
