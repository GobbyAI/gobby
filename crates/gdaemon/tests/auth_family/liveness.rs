//! The production capability liveness check against Python's `_managed_capability_is_live`,
//! `_session_is_live` and `_agent_run_is_live` (`src/gobby/servers/auth_service.py:674-721`).
//!
//! A session-kind capability reads only its session row, a run-owned one only its agent run,
//! and an execution-owned one only `managed_execution_is_login_capable` (`:681-692`). A token
//! of another kind with neither owner is never live (`:679-680`). Every failure reads as not
//! live: a malformed id, a failing query and an unreachable hub (`:690-691`, `:701-703`,
//! `:717-720`), where the agent bearer's own admission answers 503 instead.
//!
//! Each test runs on its own migrated run database on the isolated test hub, with one user,
//! machine and project, a live and an expired session, and a running agent run.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::AgentClaims;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::auth_family::liveness::HubCapabilityLiveness;
use gobby_daemon::front_door::admission::browser::CapabilityLiveness;
use gobby_test_support::database::RunDatabase;
use tokio::runtime::Runtime;

use crate::fixture_database::ready_database;

const USER: &str = "56000000-0000-4000-8000-000000000001";
const MACHINE: &str = "56000000-0000-4000-8000-000000000002";
const PROJECT: &str = "56000000-0000-4000-8000-000000000003";
/// A session whose status each test sets.
const SESSION: &str = "56000000-0000-4000-8000-0000000000a1";
/// A session that stays `expired`.
const DEAD_SESSION: &str = "56000000-0000-4000-8000-0000000000a2";
/// An agent run whose status each test sets, owned by [`SESSION`].
const RUN: &str = "56000000-0000-4000-8000-0000000000b1";
/// Ids with no row.
const UNKNOWN_SESSION: &str = "56000000-0000-4000-8000-0000000000c1";
const UNKNOWN_RUN: &str = "56000000-0000-4000-8000-0000000000c2";
const UNKNOWN_EXECUTION: &str = "56000000-0000-4000-8000-0000000000c3";
const MALFORMED: &str = "not-a-uuid";

/// Python's `LIVE_SESSION_STATUS_ORDER` (`src/gobby/storage/sessions/_constants.py:43-52`),
/// spelled out so a change on either side shows here.
const LIVE_SESSION_STATUSES: [&str; 8] = [
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];
/// The rest of Python's `ALLOWED_SESSION_STATUSES` (`src/gobby/storage/sessions/_constants.py:23-39`).
const DEAD_SESSION_STATUSES: [&str; 5] = ["completed", "cancelled", "closed", "expired", "deleted"];
/// Python's `ACTIVE_AGENT_RUN_STATUSES` (`src/gobby/storage/agents/_constants.py:44-48`):
/// `queued` is live too, whatever `_agent_run_is_live`'s docstring says.
const LIVE_RUN_STATUSES: [&str; 3] = ["queued", "pending", "running"];
/// Python's terminal run statuses (`src/gobby/storage/agents/_constants.py:50-55`).
const DEAD_RUN_STATUSES: [&str; 4] = ["success", "error", "timeout", "cancelled"];

/// A run database with the fixture rows, a sync client for changing them, and the liveness
/// check over a pool on it. Fields drop in order, the database last.
struct Fixture {
    liveness: HubCapabilityLiveness,
    client: postgres::Client,
    runtime: Runtime,
    run: RunDatabase,
}

impl Fixture {
    /// `None` after a skip line when `DATABASE_URL` is unset.
    fn open() -> Option<Self> {
        let run = ready_database()?;
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        client
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) \
                     VALUES ('{USER}', 'liveness@example.test', 'Fixture', 'unused'); \
                 INSERT INTO machines (id, hostname, owner_user_id) \
                     VALUES ('{MACHINE}', 'liveness-fixture', '{USER}'); \
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'liveness-fixture'); \
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                       seq_num) VALUES \
                     ('{SESSION}', 'ext-live', '{MACHINE}', 'test', '{PROJECT}', 'active', 1), \
                     ('{DEAD_SESSION}', 'ext-dead', '{MACHINE}', 'test', '{PROJECT}', \
                      'expired', 2); \
                 INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, \
                                         status) \
                     VALUES ('{RUN}', '{MACHINE}', '{SESSION}', 'claude', 'fixture', \
                             'running');"
            ))
            .expect("insert the fixture rows");
        let runtime = runtime();
        let pool = pool_for(run.url(), Duration::from_secs(5));
        Some(Self {
            liveness: HubCapabilityLiveness::new(Arc::new(pool)),
            client,
            runtime,
            run,
        })
    }

    /// Whether `claims` is live, read through the trait as the class B decision reads it.
    fn live(&self, claims: &AgentClaims) -> bool {
        live_through(&self.runtime, &self.liveness, claims)
    }

    fn set_session_status(&mut self, status: &str) {
        self.client
            .execute(
                "UPDATE sessions SET status = $1 WHERE id = $2::text::uuid",
                &[&status, &SESSION],
            )
            .expect("set the session status");
    }

    fn set_run_status(&mut self, status: &str) {
        self.client
            .execute(
                "UPDATE agent_runs SET status = $1 WHERE id = $2::text::uuid",
                &[&status, &RUN],
            )
            .expect("set the run status");
    }

    fn execute(&mut self, statement: &str) {
        self.client.batch_execute(statement).expect(statement);
    }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

fn pool_for(url: &str, acquire: Duration) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-auth-liveness-test".into(),
            acquire_timeout: acquire,
        },
    )
    .expect("a pool")
}

fn live_through(
    runtime: &Runtime,
    liveness: &dyn CapabilityLiveness,
    claims: &AgentClaims,
) -> bool {
    runtime.block_on(liveness.is_live(claims))
}

/// Claims of `kind` for `session`, owned by `run` or `execution` when given.
fn claims(kind: &str, session: &str, run: Option<&str>, execution: Option<&str>) -> AgentClaims {
    AgentClaims {
        kind: kind.to_owned(),
        session_id: session.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: MACHINE.to_owned(),
        agent_run_id: run.map(str::to_owned),
        managed_execution_id: execution.map(str::to_owned),
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    }
}

fn session_claims(session: &str) -> AgentClaims {
    claims("session", session, None, None)
}

fn run_claims(run: &str) -> AgentClaims {
    claims("agent_run", DEAD_SESSION, Some(run), None)
}

fn execution_claims(execution: &str) -> AgentClaims {
    claims("tool_chat", SESSION, None, Some(execution))
}

/// Revokes the managed execution's principal when dropped, so its login role never outlives
/// the test, whether it passes or fails.
pub(super) struct PrincipalGuard {
    pub(super) client: postgres::Client,
    pub(super) execution_id: String,
}

impl Drop for PrincipalGuard {
    fn drop(&mut self) {
        let _ = self.client.query_opt(
            "SELECT gobby_agent_auth.revoke_principal(p_id, 1) \
             FROM (SELECT $1::text::uuid AS p_id) AS execution \
             WHERE EXISTS (SELECT 1 FROM gobby_agent_auth.principal_bindings \
                           WHERE managed_execution_id = execution.p_id \
                             AND revoked_at IS NULL)",
            &[&self.execution_id],
        );
    }
}

/// A session-kind capability lives exactly while its row has one of Python's live statuses
/// (`src/gobby/servers/auth_service.py:694-704`), and reads only the session row: a running
/// agent run named beside it does not keep it alive (`:675-676`).
#[test]
fn session_status_set() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let mut observed = Vec::new();
    for status in LIVE_SESSION_STATUSES.iter().chain(&DEAD_SESSION_STATUSES) {
        fx.set_session_status(status);
        observed.push((*status, fx.live(&session_claims(SESSION))));
    }
    let expected: Vec<(&str, bool)> = LIVE_SESSION_STATUSES
        .iter()
        .map(|status| (*status, true))
        .chain(DEAD_SESSION_STATUSES.iter().map(|status| (*status, false)))
        .collect();
    assert_eq!(observed, expected, "session status to liveness");

    // The run is running, but a session-kind token reads only its session.
    let session_with_run = claims("session", DEAD_SESSION, Some(RUN), None);
    fx.set_session_status("active");
    assert_eq!(
        [
            ("missing row", fx.live(&session_claims(UNKNOWN_SESSION))),
            ("expired session, running run", fx.live(&session_with_run)),
            ("active again", fx.live(&session_claims(SESSION))),
        ],
        [
            ("missing row", false),
            ("expired session, running run", false),
            ("active again", true),
        ]
    );
}

/// A run-owned capability lives exactly while its run is queued, pending or running
/// (`src/gobby/servers/auth_service.py:706-721`, `src/gobby/storage/agents/_constants.py:44-48`),
/// whatever its session's status, and its run id wins over an execution id (`:677-678`).
#[test]
fn agent_run_pending_running() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    // The run claims name the expired session, so only the run can make them live.
    let mut observed = Vec::new();
    for status in LIVE_RUN_STATUSES.iter().chain(&DEAD_RUN_STATUSES) {
        fx.set_run_status(status);
        observed.push((*status, fx.live(&run_claims(RUN))));
    }
    let expected: Vec<(&str, bool)> = LIVE_RUN_STATUSES
        .iter()
        .map(|status| (*status, true))
        .chain(DEAD_RUN_STATUSES.iter().map(|status| (*status, false)))
        .collect();
    assert_eq!(observed, expected, "run status to liveness");

    fx.set_run_status("running");
    let run_and_unknown_execution = claims(
        "agent_run",
        DEAD_SESSION,
        Some(RUN),
        Some(UNKNOWN_EXECUTION),
    );
    let unknown_run_and_live_session = claims("agent_run", SESSION, Some(UNKNOWN_RUN), None);
    assert_eq!(
        [
            ("missing run", fx.live(&run_claims(UNKNOWN_RUN))),
            (
                "unknown run beside a live session",
                fx.live(&unknown_run_and_live_session)
            ),
            (
                "running run beside an unknown execution",
                fx.live(&run_and_unknown_execution)
            ),
        ],
        [
            ("missing run", false),
            ("unknown run beside a live session", false),
            ("running run beside an unknown execution", true),
        ]
    );
}

/// An execution-owned capability lives exactly while the hub's
/// `managed_execution_is_login_capable` says so (`src/gobby/servers/auth_service.py:681-692`):
/// true once its principal is issued, false once it is revoked and for an unknown execution.
/// A token of another kind with neither a run nor an execution is never live (`:679-680`),
/// even beside an active session.
#[test]
fn managed_execution_function() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    // A fresh execution id per run, so its login role never collides with a leftover.
    let execution_id = uuid::Uuid::new_v4().to_string();
    let password = format!("gobby-liveness-test-{}", uuid::Uuid::new_v4().simple());
    fx.client
        .query_one(
            "SELECT role_name FROM gobby_agent_auth.issue_tool_principal( \
                 $1::text::uuid, $2::text::uuid, $3::text::uuid, \
                 clock_timestamp() + INTERVAL '10 minutes', $4)",
            &[&execution_id, &SESSION, &MACHINE, &password],
        )
        .expect("issue the managed execution's principal");
    let _guard = PrincipalGuard {
        client: connect_readwrite_without_grant(fx.run.url()).expect("a cleanup connection"),
        execution_id: execution_id.clone(),
    };
    let issued = fx.live(&execution_claims(&execution_id));
    fx.client
        .query_one(
            "SELECT gobby_agent_auth.revoke_principal($1::text::uuid, 1)",
            &[&execution_id],
        )
        .expect("revoke the principal");
    let revoked = fx.live(&execution_claims(&execution_id));
    assert_eq!(
        [
            ("issued", issued),
            ("revoked", revoked),
            ("unknown", fx.live(&execution_claims(UNKNOWN_EXECUTION))),
            (
                "no owner beside an active session",
                fx.live(&claims("tool_chat", SESSION, None, None))
            ),
            ("active session control", fx.live(&session_claims(SESSION))),
        ],
        [
            ("issued", true),
            ("revoked", false),
            ("unknown", false),
            ("no owner beside an active session", false),
            ("active session control", true),
        ]
    );
}

/// A malformed session, run or execution id fails its query, which Python reads as not live
/// (`src/gobby/servers/auth_service.py:690-691`, `:701-703`, `:717-720`); well-formed live ids
/// in the same fixture stay live.
#[test]
fn malformed_id_not_live() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    assert_eq!(
        [
            ("malformed session", fx.live(&session_claims(MALFORMED))),
            ("malformed run", fx.live(&run_claims(MALFORMED))),
            ("malformed execution", fx.live(&execution_claims(MALFORMED))),
            ("live session", fx.live(&session_claims(SESSION))),
            ("running run", fx.live(&run_claims(RUN))),
        ],
        [
            ("malformed session", false),
            ("malformed run", false),
            ("malformed execution", false),
            ("live session", true),
            ("running run", true),
        ]
    );
}

/// Storage failures fail closed (`src/gobby/servers/auth_service.py:690-691`, `:701-703`,
/// `:717-720`): a query against a missing table, and every branch over a hub nothing answers
/// on, read as not live. The live control rows read through a reachable hub first.
#[test]
fn db_error_not_live() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let controls = [
        ("live session", fx.live(&session_claims(SESSION))),
        ("running run", fx.live(&run_claims(RUN))),
    ];

    // Nothing listens on port 9, so no connection can be made.
    let dead_hub = HubCapabilityLiveness::new(Arc::new(pool_for(
        "postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test",
        Duration::from_secs(1),
    )));
    let unreachable = [
        (
            "session, no hub",
            live_through(&fx.runtime, &dead_hub, &session_claims(SESSION)),
        ),
        (
            "run, no hub",
            live_through(&fx.runtime, &dead_hub, &run_claims(RUN)),
        ),
        (
            "execution, no hub",
            live_through(&fx.runtime, &dead_hub, &execution_claims(UNKNOWN_EXECUTION)),
        ),
    ];

    fx.execute(
        "ALTER TABLE agent_runs RENAME TO agent_runs_moved; \
         ALTER TABLE sessions RENAME TO sessions_moved;",
    );
    let failing = [
        ("session, missing table", fx.live(&session_claims(SESSION))),
        ("run, missing table", fx.live(&run_claims(RUN))),
    ];

    assert_eq!(
        (controls, unreachable, failing),
        (
            [("live session", true), ("running run", true)],
            [
                ("session, no hub", false),
                ("run, no hub", false),
                ("execution, no hub", false),
            ],
            [
                ("session, missing table", false),
                ("run, missing table", false),
            ],
        )
    );
}
