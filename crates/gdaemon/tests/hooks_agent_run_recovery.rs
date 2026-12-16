//! The pooled [`AgentRunRecovery`] answers through `gobby_agents::session_port::recover_agent_run`
//! with the machine, session and hint it is given, each in its own place. The lookup's own rules
//! are pinned in `crates/gagents/tests/recover_agent_run.rs`; these rows tell a swapped or
//! dropped argument apart. They skip when no test database URL is set.

use std::{sync::Arc, time::Duration};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
};
use gobby_daemon::hook_activation_reconcile::{
    AgentRunLookup, AgentRunRecovery, PooledAgentRunRecovery, RecoveredAgentRun,
};
use gobby_test_support::database::RunDatabase;
use uuid::Uuid;

const OWNER: Uuid = Uuid::from_u128(0xa001);
const MACHINE: Uuid = Uuid::from_u128(0xa101);
const REMOTE: Uuid = Uuid::from_u128(0xa102);
const PROJECT: Uuid = Uuid::from_u128(0xa201);
const PARENT: Uuid = Uuid::from_u128(0xa301);
/// The child session of `LINKED` and the session `HINTED` claimed, both on `MACHINE`.
const SESSION: Uuid = Uuid::from_u128(0xa302);
/// `SESSION`'s most recently updated run: the session-link answer.
const LINKED: Uuid = Uuid::from_u128(0xa401);
/// An older run that claimed `SESSION`: the answer only when it is the hint.
const HINTED: Uuid = Uuid::from_u128(0xa402);

struct Fixture {
    recovery: PooledAgentRunRecovery,
    _run: RunDatabase,
}

fn fixture() -> Option<Fixture> {
    let run = crate::fixture_database::ready_database()?;
    let mut db = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    db.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'run-recovery@example.test', 'Synthetic', 'synthetic')",
        &[&OWNER],
    )
    .expect("seed the owner");
    for machine in [MACHINE, REMOTE] {
        db.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &OWNER],
        )
        .expect("seed a machine");
    }
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'run-recovery-synthetic')",
        &[&PROJECT],
    )
    .expect("seed the project");
    for session in [PARENT, SESSION] {
        db.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ($1, $2, $3, 'synthetic', $4)",
            &[&session, &session.to_string(), &MACHINE, &PROJECT],
        )
        .expect("seed a session");
    }
    for (id, child, claimed, name, minute) in [
        (LINKED, Some(SESSION), None, "linked", 5_i32),
        (HINTED, None, Some(SESSION), "hinted", 1_i32),
    ] {
        db.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     claimed_session_id, provider, workflow_name, agent_name,
                                     prompt, status, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 'synthetic', $6 || '-workflow', $6 || '-agent',
                     $6 || '-prompt', 'running',
                     TIMESTAMPTZ '2026-01-01 12:00:00+00' + make_interval(mins => $7),
                     TIMESTAMPTZ '2026-01-01 12:00:00+00' + make_interval(mins => $7))",
            &[&id, &MACHINE, &PARENT, &child, &claimed, &name, &minute],
        )
        .expect("seed a run");
    }
    let pool = Pool::build(
        run.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-agent-run-recovery-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a pool");
    Some(Fixture {
        recovery: PooledAgentRunRecovery::new(Arc::new(pool)),
        _run: run,
    })
}

fn found(id: Uuid, name: &str) -> AgentRunLookup {
    AgentRunLookup::Found(RecoveredAgentRun {
        id,
        workflow_name: Some(format!("{name}-workflow")),
        agent_name: Some(format!("{name}-agent")),
        prompt: Some(format!("{name}-prompt")),
    })
}

fn lookup(fixture: &Fixture, machine: Uuid, session: Uuid, hint: Option<Uuid>) -> AgentRunLookup {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(fixture.recovery.lookup(machine, session, hint))
}

/// The machine and session reach their own places: the session's run on its machine is found,
/// and the same pair swapped finds nothing.
#[test]
fn pooled_recovery_finds_the_sessions_run_on_its_machine() {
    let Some(fixture) = fixture() else { return };
    assert_eq!(
        lookup(&fixture, MACHINE, SESSION, None),
        found(LINKED, "linked")
    );
    assert_eq!(
        lookup(&fixture, SESSION, MACHINE, None),
        AgentRunLookup::ConfirmedAbsent
    );
}

/// The machine confines the read: the same session asked on another machine has no run.
#[test]
fn pooled_recovery_confines_the_read_to_the_given_machine() {
    let Some(fixture) = fixture() else { return };
    assert_eq!(
        lookup(&fixture, REMOTE, SESSION, None),
        AgentRunLookup::ConfirmedAbsent
    );
}

/// The hint reaches the lookup: a run bound to the session wins over the newest linked run.
#[test]
fn pooled_recovery_passes_the_hint() {
    let Some(fixture) = fixture() else { return };
    assert_eq!(
        lookup(&fixture, MACHINE, SESSION, Some(HINTED)),
        found(HINTED, "hinted")
    );
}
