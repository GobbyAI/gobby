//! Run recovery over a machine's ended runs, on a migrated database of its own with a fake host,
//! process groups and uptime.
//!
//! A row about a claim that is left alone also seeds [`World::control`], an ended run whose agent
//! is proven gone and whose claim must be released in the same pass, so that the row cannot pass
//! by the step doing nothing. Every such row asserts the control first.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::effects::EffectFailure;
use gobby_agents::run_recovery::{
    GroupState, Pass, PassOutcome, RecoveryPair, RecoveryPorts, RunRecovery,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "run_recovery/os.rs"]
mod os;
#[path = "run_recovery/parts.rs"]
mod parts;
#[path = "run_recovery/presence.rs"]
mod presence;
#[path = "run_recovery/recover.rs"]
mod recover;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const OTHER_MACHINE: Uuid = Uuid::from_u128(202);
const PARENT: Uuid = Uuid::from_u128(301);
const DEPLOYMENT: &str = "0123456789abcdef";
const APPLICATION: &str = "gobby-gdaemon-run-recovery-test";
/// The number of the control run, which no row uses for its own.
const CONTROL: u128 = 900;
/// The process group of an agent that is gone.
const DEAD_GROUP: i64 = 7001;
/// The process group of an agent that still runs.
const LIVE_GROUP: i64 = 7002;
/// Thirty days: older than any attempt a row seeds, so a machine up this long has not restarted
/// since.
const LONG_UPTIME: Duration = Duration::from_secs(86_400 * 30);
/// The host budget a pass gets in rows that do not test the budget. The budget is wall-clock
/// time from the start of the pass, hub queries included, so it is long enough that a slow hub
/// never ends one of these passes before its last question.
const HOST_BUDGET: Duration = Duration::from_secs(10);
/// The host budget of a pass in the row that tests the budget, given through
/// [`World::pass_within`].
const BUDGET_ROW_BUDGET: Duration = Duration::from_secs(2);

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
               ('50000000-0000-0000-0000-000000000001', 'recovery@example.test',
                'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('{MACHINE}', 'recovery', '50000000-0000-0000-0000-000000000001'),
               ('{OTHER_MACHINE}', 'recovery-other', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'recovery');
             INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{PARENT}', 'recovery-parent', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active');
             INSERT INTO deployment_runtime
               (deployment_token, fencing_epoch, grant_signing_secret) VALUES
               ('{DEPLOYMENT}', 1, 'synthetic');"
        ))
        .expect("fixture rows");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            // Three: the pass, a rival that holds a row, and a reader.
            max_size: 3,
            application_name: APPLICATION.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("fixture pool")
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    let world = World {
        pool: &pool,
        url: database.url(),
        panes: Mutex::default(),
        groups: Mutex::new(HashMap::from([
            (DEAD_GROUP as i32, GroupState::Dead),
            (LIVE_GROUP as i32, GroupState::Alive),
        ])),
        uptime: Mutex::new(Some(LONG_UPTIME)),
        uptime_calls: Mutex::new(0),
        asked: Mutex::default(),
        meanwhile: Mutex::default(),
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(test(&world));
}

/// What the host says about a terminal attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    Here,
    Gone,
    /// The host answers with an error.
    Failing,
    /// The host holds another attempt.
    Other,
    /// The host answers only after this long.
    Slow(Duration),
}

/// What a stop does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Confirmed,
    Cancelled,
    Uncertain,
}

/// A host terminal that records each question and stop.
#[derive(Debug)]
struct Pane {
    presence: Mutex<Presence>,
    quiesce_failure: Mutex<Option<EffectFailure>>,
    stop: Stop,
    stops: Mutex<usize>,
}

impl Pane {
    fn new(presence: Presence) -> Self {
        Self {
            presence: Mutex::new(presence),
            quiesce_failure: Mutex::new(None),
            stop: Stop::Confirmed,
            stops: Mutex::new(0),
        }
    }

    fn stopping(self, stop: Stop) -> Self {
        Self { stop, ..self }
    }

    fn stops(&self) -> usize {
        *self.stops.lock().expect("stop counter")
    }
}

fn host_failure() -> EffectFailure {
    EffectFailure {
        code: "synthetic_host_failure".to_owned(),
        stage: None,
    }
}

struct HostPane {
    pane: Arc<Pane>,
}

impl RunTerminal for HostPane {
    fn present<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async move {
            let presence = *self.pane.presence.lock().expect("presence");
            match presence {
                Presence::Here => Ok(Held::Attempt(true)),
                Presence::Gone => Ok(Held::Attempt(false)),
                Presence::Failing => Err(host_failure()),
                Presence::Other => Ok(Held::OtherAttempt),
                Presence::Slow(delay) => {
                    tokio::time::sleep(delay).await;
                    Ok(Held::Attempt(true))
                }
            }
        })
    }

    fn capture<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async move { Ok(Held::Attempt(None)) })
    }

    fn quiesce<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<(), EffectFailure>> {
        Box::pin(async move {
            self.pane
                .quiesce_failure
                .lock()
                .expect("quiesce reply")
                .take()
                .map_or(Ok(()), Err)
        })
    }

    fn stop<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
        _: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async move {
            *self.pane.stops.lock().expect("stop counter") += 1;
            Ok(Held::Attempt(match self.pane.stop {
                Stop::Confirmed => {
                    *self.pane.presence.lock().expect("presence") = Presence::Gone;
                    StopOutcome::Confirmed
                }
                Stop::Cancelled => StopOutcome::Cancelled,
                Stop::Uncertain => StopOutcome::Uncertain,
            }))
        })
    }
}

#[test]
fn recovery_quiesces_before_the_stop() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world
            .run(
                1,
                Seed {
                    terminal: Some(Term {
                        state: "exited",
                        presence: Presence::Here,
                        ..gone()
                    }),
                    ..ended()
                },
            )
            .await;
        let pane = world.panes.lock().expect("panes")[&terminal_of(run)].clone();
        *pane.quiesce_failure.lock().expect("quiesce reply") = Some(EffectFailure {
            code: "codex_thread_not_stopped".to_owned(),
            stage: None,
        });

        world.once().await;
        world.assert_recovered(control, "control run").await;
        assert_eq!(
            pane.stops(),
            0,
            "quiesce refusal must prevent recovery stop"
        );
        world.assert_untouched(run, "quiesce refused").await;

        world.once().await;
        assert_eq!(pane.stops(), 1, "a later quiesce permits recovery stop");
        world.assert_recovered(run, "stopped and confirmed").await;
    });
}

struct World<'a> {
    pool: &'a Pool,
    /// The fixture database's owner URL, for statements the pool's role may not run.
    url: &'a str,
    /// By terminal.
    panes: Mutex<HashMap<Uuid, Arc<Pane>>>,
    groups: Mutex<HashMap<i32, GroupState>>,
    uptime: Mutex<Option<Duration>>,
    /// How many times a pass read the uptime.
    uptime_calls: Mutex<usize>,
    /// Every terminal the host was asked about, in order.
    asked: Mutex<Vec<Uuid>>,
    /// A rival's statements, run once after the pair of this run is read.
    meanwhile: Mutex<HashMap<Uuid, Vec<String>>>,
}

impl RecoveryPorts for World<'_> {
    fn terminal(&self, run_id: Uuid, terminal_id: Uuid) -> Box<dyn RunTerminal + '_> {
        assert_eq!(terminal_id, terminal_of(run_id), "the run's own terminal");
        self.asked.lock().expect("asked").push(terminal_id);
        let pane = self.panes.lock().expect("panes")[&terminal_id].clone();
        Box::new(HostPane { pane })
    }

    fn group(&self, pgid: i32) -> GroupState {
        self.groups
            .lock()
            .expect("groups")
            .get(&pgid)
            .copied()
            .unwrap_or(GroupState::Unknown)
    }

    fn uptime(&self) -> Option<Duration> {
        *self.uptime_calls.lock().expect("uptime calls") += 1;
        *self.uptime.lock().expect("uptime")
    }

    fn after_read<'a>(&'a self, pair: &'a RecoveryPair) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let statements = self
                .meanwhile
                .lock()
                .expect("rival writes")
                .remove(&pair.run_id);
            for statement in statements.unwrap_or_default() {
                execute(self.pool, &statement).await;
            }
        })
    }
}

fn run_id(n: u128) -> Uuid {
    Uuid::from_u128(10_000 + n)
}

fn child_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 10_000)
}

fn terminal_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 20_000)
}

fn task_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 30_000)
}

/// A recorded terminal.
#[derive(Debug, Clone, Copy)]
struct Term {
    state: &'static str,
    host_epoch: Option<&'static str>,
    /// `terminals.process.pgid`; `None` leaves it out, as an invalid value is seeded as text.
    pgid: Option<i64>,
    presence: Presence,
    /// How long before now the attempt started.
    attempt_age: Duration,
}

/// A terminal the host no longer holds, with a dead group.
const fn gone() -> Term {
    Term {
        state: "live",
        host_epoch: Some("epoch-current"),
        pgid: Some(DEAD_GROUP),
        presence: Presence::Gone,
        attempt_age: Duration::from_secs(3_600),
    }
}

/// One ended run, its child session and the task that session claims.
#[derive(Debug, Clone, Copy)]
struct Seed {
    status: &'static str,
    terminal_reason: Option<&'static str>,
    machine: Uuid,
    pid: Option<i32>,
    session_status: &'static str,
    terminal: Option<Term>,
    claimed: bool,
}

/// An errored run on this machine, with an expired session and a gone terminal.
const fn ended() -> Seed {
    Seed {
        status: "error",
        terminal_reason: None,
        machine: MACHINE,
        pid: None,
        session_status: "expired",
        terminal: Some(gone()),
        claimed: true,
    }
}

impl World<'_> {
    /// Seed run `n` with its child session, its claimed task with a dispatch mutex and claim
    /// variables, and its terminal. Answers the run's id.
    async fn run(&self, n: u128, seed: Seed) -> Uuid {
        let run = run_id(n);
        let child = child_of(run);
        let task = task_of(run);
        let seq = i32::try_from(n).expect("small run number") + 10;
        let client = self.pool.get().await.expect("seed connection");
        client
            .execute(
                "INSERT INTO agent_runs
                   (id, machine_id, parent_session_id, provider, prompt, status, pid,
                    terminal_reason, started_at, created_at)
                 VALUES ($1, $2, $3, 'fixture', '', $4, $5, $6,
                    now() - interval '2 hours', now() - interval '2 hours')",
                &[
                    &run,
                    &seed.machine,
                    &PARENT,
                    &seed.status,
                    &seed.pid,
                    &seed.terminal_reason,
                ],
            )
            .await
            .expect("seed run");
        client
            .execute(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status,
                    agent_run_id, created_at, updated_at)
                 VALUES ($1, $2, $3, 'codex', $4, $5, $6, $7,
                    now() - interval '2 hours', now() - interval '90 minutes')",
                &[
                    &child,
                    &child.to_string(),
                    &seed.machine,
                    &PROJECT,
                    &seq,
                    &seed.session_status,
                    &run,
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
        let owner = seed.claimed.then_some(child);
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache,
                    claimed_by_session_id, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $6, $5,
                    TIMESTAMPTZ '2026-01-01 00:00:00+00', TIMESTAMPTZ '2026-01-01 00:00:00+00')",
                &[
                    &task,
                    &PROJECT,
                    &format!("task {n}"),
                    &seq,
                    &owner,
                    &seq.to_string(),
                ],
            )
            .await
            .expect("seed task");
        client
            .execute(
                "INSERT INTO task_dispatch_mutex (task_id, lease_holder, run_id, action_kind)
                 VALUES ($1, 'fixture', $2, 'spawn')",
                &[&task, &run],
            )
            .await
            .expect("seed mutex");
        let variables = json!({
            "claimed_tasks": {task.to_string(): format!("#{seq}")},
            "task_claimed": true,
            "active_task_id": task.to_string(),
            "task_edited_files": {task.to_string(): ["src/edited.rs"]},
        });
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&child, &variables],
            )
            .await
            .expect("seed variables");
        if let Some(term) = seed.terminal {
            self.terminal(run, seed.machine, term).await;
        }
        run
    }

    async fn terminal(&self, run: Uuid, machine: Uuid, term: Term) {
        let terminal = terminal_of(run);
        let process = term
            .pgid
            .map(|pgid| json!({"pgid": pgid, "start_time": 1_700_000_000.0}));
        let attached = term.state == "live" || term.state == "orphaned";
        let client = self.pool.get().await.expect("terminal connection");
        client
            .execute(
                "INSERT INTO terminals
                   (id, backend, ownership, state, spawn_key, machine_id, project_id,
                    agent_run_id, locator, locator_key, host_epoch, process, attempt_started_at)
                 VALUES ($1, 'native', 'gobby', $2, 'spawn-' || $1::uuid::text, $3, $4, $5,
                    CASE WHEN $6 THEN '{\"synthetic\": true}'::jsonb END,
                    CASE WHEN $6 THEN 'synthetic-' || $1::uuid::text END,
                    CASE WHEN $2 <> 'pending' THEN $7 END, $8,
                    now() - $9::float8 * interval '1 second')",
                &[
                    &terminal,
                    &term.state,
                    &machine,
                    &PROJECT,
                    &run,
                    &attached,
                    &term.host_epoch,
                    &process,
                    &term.attempt_age.as_secs_f64(),
                ],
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
        self.panes
            .lock()
            .expect("panes")
            .insert(terminal, Arc::new(Pane::new(term.presence)));
    }

    /// Replace a terminal's host behaviour.
    fn pane(&self, run: Uuid, pane: Pane) -> Arc<Pane> {
        let pane = Arc::new(pane);
        self.panes
            .lock()
            .expect("panes")
            .insert(terminal_of(run), pane.clone());
        pane
    }

    /// An ended run whose agent is proven gone.
    async fn control(&self) -> Uuid {
        self.run(CONTROL, ended()).await
    }

    /// Run `statement` once after the pair of `run` is read.
    fn meanwhile(&self, run: Uuid, statement: String) {
        self.meanwhile
            .lock()
            .expect("rival writes")
            .entry(run)
            .or_default()
            .push(statement);
    }

    fn asked(&self) -> Vec<Uuid> {
        self.asked.lock().expect("asked").clone()
    }

    async fn pass(&self, recovery: &mut RunRecovery) -> PassOutcome {
        self.pass_holding(recovery, &[]).await
    }

    async fn pass_holding(&self, recovery: &mut RunRecovery, held: &[Uuid]) -> PassOutcome {
        self.pass_as(recovery, held, HOST_BUDGET).await
    }

    /// A pass with `budget` in place of [`HOST_BUDGET`].
    async fn pass_within(&self, recovery: &mut RunRecovery, budget: Duration) -> PassOutcome {
        self.pass_as(recovery, &[], budget).await
    }

    async fn pass_as(
        &self,
        recovery: &mut RunRecovery,
        held: &[Uuid],
        budget: Duration,
    ) -> PassOutcome {
        recovery
            .pass(&Pass {
                pool: self.pool,
                sessions: Arc::new(|_| {}),
                machine_id: MACHINE,
                ports: self,
                held_terminals: held,
                host_budget: budget,
            })
            .await
    }

    async fn once(&self) -> PassOutcome {
        self.pass(&mut RunRecovery::default()).await
    }

    async fn owner(&self, task: Uuid) -> Option<Uuid> {
        let client = self.pool.get().await.expect("read connection");
        client
            .query_one(
                "SELECT claimed_by_session_id FROM tasks WHERE id = $1",
                &[&task],
            )
            .await
            .expect("task row")
            .get(0)
    }

    async fn variables(&self, session: Uuid) -> Value {
        let client = self.pool.get().await.expect("read connection");
        client
            .query_opt(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&session],
            )
            .await
            .expect("variables read")
            .map_or(Value::Null, |row| row.get(0))
    }

    async fn mutexes(&self, run: Uuid) -> i64 {
        let client = self.pool.get().await.expect("read connection");
        client
            .query_one(
                "SELECT count(*) FROM task_dispatch_mutex WHERE run_id = $1",
                &[&run],
            )
            .await
            .expect("mutex count")
            .get(0)
    }

    async fn terminal_state(&self, run: Uuid) -> String {
        let client = self.pool.get().await.expect("read connection");
        client
            .query_one(
                "SELECT state FROM terminals WHERE id = $1",
                &[&terminal_of(run)],
            )
            .await
            .expect("terminal row")
            .get(0)
    }

    async fn session_status(&self, session: Uuid) -> String {
        let client = self.pool.get().await.expect("read connection");
        client
            .query_one("SELECT status FROM sessions WHERE id = $1", &[&session])
            .await
            .expect("session row")
            .get(0)
    }

    /// The run's claim, mutex and claim variables are gone; edit attribution stays.
    async fn assert_recovered(&self, run: Uuid, what: &str) {
        let task = task_of(run);
        assert_eq!(
            self.owner(task).await,
            None,
            "{what}: the claim is released"
        );
        assert_eq!(
            self.mutexes(run).await,
            0,
            "{what}: the dispatch mutex is deleted"
        );
        let variables = self.variables(child_of(run)).await;
        assert_eq!(
            variables["claimed_tasks"],
            json!({}),
            "{what}: claimed_tasks cleared"
        );
        assert_eq!(
            variables["task_claimed"],
            json!(false),
            "{what}: task_claimed cleared"
        );
        assert_eq!(
            variables["task_edited_files"][task.to_string()],
            json!(["src/edited.rs"]),
            "{what}: edit attribution kept"
        );
    }

    /// The run's claim, mutex and claim variables are all still there.
    async fn assert_untouched(&self, run: Uuid, what: &str) {
        let task = task_of(run);
        assert_eq!(
            self.owner(task).await,
            Some(child_of(run)),
            "{what}: the claim stays"
        );
        assert_eq!(
            self.mutexes(run).await,
            1,
            "{what}: the dispatch mutex stays"
        );
        let variables = self.variables(child_of(run)).await;
        assert_eq!(
            variables["task_claimed"],
            json!(true),
            "{what}: task_claimed stays"
        );
    }
}

impl World<'_> {
    /// Runs `statement` as the fixture database's owner, on its own thread so the blocking
    /// client never runs inside the test's runtime.
    fn fault(&self, statement: &str) {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    connect_readwrite_without_grant(self.url)
                        .expect("fault connection")
                        .batch_execute(statement)
                        .expect("install the fault");
                })
                .join()
                .expect("fault thread");
        });
    }
}

async fn execute(pool: &Pool, statement: &str) {
    pool.get()
        .await
        .expect("rival connection")
        .batch_execute(statement)
        .await
        .expect("rival write");
}
