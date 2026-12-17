//! Witnesses for the native `stop_agent` and `kill_agent` request checks against
//! `src/gobby/mcp_proxy/tools/agents_lifecycle_tools.py`, over synthetic definitions.

#[allow(
    dead_code,
    reason = "shared with tests/mailbox.rs; this binary uses Fixture::open only"
)]
mod mailbox_support;

use anyhow::Result;
use gobby_agents::messaging::admission::{DefinitionFacts, DefinitionSource};
use gobby_agents::messaging::{Message, WakeDispatcher, WakeOutcome};
use gobby_agents::termination_authority::not_owned_refusal;
use gobby_agents::termination_requests::{
    KillRequest, KillSignal, KillStatus, check_kill, check_stop,
};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::route_family::BoxFut;
use mailbox_support::Fixture;
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

const PLAIN: &str = "synthetic-plain";
const BROKEN: &str = "synthetic-broken";
const STORE_DOWN: &str = "definition store is down";

/// `BROKEN` is a storage failure; every other role is enabled with no capability.
struct FixtureDefinitions;

impl DefinitionSource for FixtureDefinitions {
    fn enabled<'a>(
        &'a self,
        role: &'a str,
        _project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        Box::pin(async move {
            if role == BROKEN {
                return Err(DomainError::new(DomainErrorClass::Internal, STORE_DOWN));
            }
            Ok(Some(DefinitionFacts {
                capabilities: Vec::new(),
                message_sender_capabilities: Vec::new(),
            }))
        })
    }
}

/// A checked request reduced to what the witnesses compare.
type Outcome<T> = Result<Result<T, Value>, String>;
type Kill = Outcome<(Uuid, KillSignal, KillStatus)>;

fn refused<T>(error: &str) -> Outcome<T> {
    Ok(Err(json!({"success": false, "error": error})))
}

fn not_owned<T>(run: Uuid) -> Outcome<T> {
    Ok(Err(not_owned_refusal(&run.to_string())))
}

/// `kill_agent`'s defaults.
const KILL: KillRequest<'static> = KillRequest {
    run_id: None,
    session_id: None,
    signal: "TERM",
    force: false,
    status: None,
};

/// A spawner, its child, the child's run, and a seat outside the chain.
struct Seats {
    fixture: Fixture,
    machine: Uuid,
    project: Uuid,
    spawner: Uuid,
    child: Uuid,
    stranger: Uuid,
    run: Uuid,
}

impl Seats {
    async fn open() -> Result<Self> {
        let fixture = Fixture::open().await?;
        let user = Uuid::new_v4();
        let machine = Uuid::new_v4();
        let project = Uuid::new_v4();
        let client = &fixture.client;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'requests@example.invalid', 'fixture', 'fixture')",
                &[&user],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&machine, &user],
            )
            .await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'requests-fixture')",
                &[&project],
            )
            .await?;
        let mut seats = Self {
            fixture,
            machine,
            project,
            spawner: Uuid::nil(),
            child: Uuid::nil(),
            stranger: Uuid::nil(),
            run: Uuid::nil(),
        };
        seats.spawner = seats.session(None, 0, PLAIN).await?;
        seats.child = seats.session(Some(seats.spawner), 1, PLAIN).await?;
        let root = seats.session(None, 0, PLAIN).await?;
        seats.stranger = seats.session(Some(root), 1, PLAIN).await?;
        seats.run = seats.run(Some(seats.child), "running", 100).await?;
        Ok(seats)
    }

    fn client(&self) -> &Client {
        &self.fixture.client
    }

    async fn session(&self, parent: Option<Uuid>, depth: i32, role: &str) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.client()
            .execute(
                "INSERT INTO sessions
                    (id, external_id, machine_id, source, project_id, status, agent_depth,
                     parent_session_id)
                 VALUES ($1, $2, $3, 'codex', $4, 'idle', $5, $6)",
                &[
                    &id,
                    &id.to_string(),
                    &self.machine,
                    &self.project,
                    &depth,
                    &parent,
                ],
            )
            .await?;
        self.client()
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1, jsonb_build_object('_agent_type', $2::text))",
                &[&id, &role],
            )
            .await?;
        Ok(id)
    }

    /// A run of the spawner's, created `created` seconds after the epoch.
    async fn run(&self, child: Option<Uuid>, status: &str, created: i32) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.client()
            .execute(
                "INSERT INTO agent_runs
                    (id, machine_id, parent_session_id, child_session_id, provider, prompt,
                     status, created_at, completed_at)
                 VALUES ($1, $2, $3, $4, 'fixture', '', $5, to_timestamp($6::int),
                    CASE WHEN $5 IN ('pending', 'running') THEN NULL
                         ELSE to_timestamp($6::int) END)",
                &[&id, &self.machine, &self.spawner, &child, &status, &created],
            )
            .await?;
        Ok(id)
    }

    async fn stop(&self, caller: Option<Uuid>, run_id: &str) -> Outcome<Option<Uuid>> {
        check_stop(&self.fixture.pool, &FixtureDefinitions, caller, run_id)
            .await
            .map(|checked| checked.map(|run| run.map(|run| run.id)))
            .map_err(|error| error.to_string())
    }

    async fn kill(&self, caller: Option<Uuid>, request: KillRequest<'_>) -> Kill {
        check_kill(
            &self.fixture.pool,
            &FixtureDefinitions,
            caller,
            Some(self.project),
            request,
        )
        .await
        .map(|checked| checked.map(|kill| (kill.run.id, kill.signal, kill.status)))
        .map_err(|error| error.to_string())
    }
}

fn admitted(run: Uuid, status: KillStatus) -> Kill {
    Ok(Ok((run, KillSignal::Term, status)))
}

#[tokio::test]
async fn stop_admits_an_owner_and_returns_the_run() -> Result<()> {
    let seats = Seats::open().await?;
    let run = seats.run.to_string();
    for caller in [None, Some(seats.child), Some(seats.spawner)] {
        assert_eq!(
            seats.stop(caller, &run).await,
            Ok(Ok(Some(seats.run))),
            "{caller:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn stop_refuses_a_stranger_with_the_typed_code() -> Result<()> {
    let seats = Seats::open().await?;
    assert_eq!(
        seats
            .stop(Some(seats.stranger), &seats.run.to_string())
            .await,
        not_owned(seats.run)
    );
    Ok(())
}

#[tokio::test]
async fn stop_reports_a_missing_or_malformed_run_as_absent() -> Result<()> {
    let seats = Seats::open().await?;
    let missing = Uuid::new_v4().to_string();
    for run_id in [missing.as_str(), "not-a-run", ""] {
        assert_eq!(
            seats.stop(Some(seats.stranger), run_id).await,
            Ok(Ok(None)),
            "{run_id:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn kill_rejects_an_unknown_status_before_the_signal() -> Result<()> {
    let seats = Seats::open().await?;
    for status in ["done", "Success", ""] {
        let request = KillRequest {
            status: Some(status),
            signal: "STOP",
            ..KILL
        };
        assert_eq!(
            seats.kill(Some(seats.child), request).await,
            refused(&format!(
                "Invalid status '{status}'. Allowed: cancelled, error, success"
            ))
        );
    }
    Ok(())
}

#[tokio::test]
async fn kill_rejects_an_unknown_signal_before_the_run_lookup() -> Result<()> {
    let seats = Seats::open().await?;
    let request = KillRequest {
        run_id: Some("not-a-run"),
        signal: "stop",
        ..KILL
    };
    assert_eq!(
        seats.kill(Some(seats.child), request).await,
        refused("Invalid signal 'STOP'. Allowed: HUP, INT, KILL, QUIT, TERM")
    );
    Ok(())
}

#[tokio::test]
async fn kill_reads_the_signal_in_any_case_and_force_overrides_it() -> Result<()> {
    let seats = Seats::open().await?;
    for (signal, force, expected) in [
        ("term", false, KillSignal::Term),
        ("Kill", false, KillSignal::Kill),
        ("INT", false, KillSignal::Int),
        ("hup", false, KillSignal::Hup),
        ("quit", false, KillSignal::Quit),
        ("INT", true, KillSignal::Kill),
        ("not-a-signal", true, KillSignal::Kill),
    ] {
        let request = KillRequest {
            signal,
            force,
            ..KILL
        };
        assert_eq!(
            seats.kill(Some(seats.child), request).await,
            Ok(Ok((seats.run, expected, KillStatus::Success))),
            "{signal} force={force}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn kill_without_a_target_ends_the_callers_own_run_as_success() -> Result<()> {
    let seats = Seats::open().await?;
    for session_id in [None, Some("")] {
        let request = KillRequest { session_id, ..KILL };
        assert_eq!(
            seats.kill(Some(seats.child), request).await,
            admitted(seats.run, KillStatus::Success),
            "{session_id:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn kill_without_a_target_or_a_caller_is_refused() -> Result<()> {
    let seats = Seats::open().await?;
    for session_id in [None, Some("")] {
        let request = KillRequest { session_id, ..KILL };
        assert_eq!(
            seats.kill(None, request).await,
            refused("Either run_id or session_id required (or active context)"),
            "{session_id:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn kill_by_session_prefers_an_active_run_to_a_newer_finished_one() -> Result<()> {
    let seats = Seats::open().await?;
    seats.run(Some(seats.child), "success", 200).await?;
    let child = seats.child.to_string();
    let request = KillRequest {
        session_id: Some(&child),
        ..KILL
    };
    assert_eq!(
        seats.kill(Some(seats.spawner), request).await,
        admitted(seats.run, KillStatus::Cancelled)
    );
    Ok(())
}

#[tokio::test]
async fn kill_by_session_falls_back_to_the_newest_finished_run() -> Result<()> {
    let seats = Seats::open().await?;
    let finished = seats.session(Some(seats.spawner), 1, PLAIN).await?;
    seats.run(Some(finished), "error", 100).await?;
    let newest = seats.run(Some(finished), "success", 300).await?;
    seats.run(Some(finished), "cancelled", 200).await?;
    let finished = finished.to_string();
    let request = KillRequest {
        session_id: Some(&finished),
        ..KILL
    };
    assert_eq!(
        seats.kill(Some(seats.spawner), request).await,
        admitted(newest, KillStatus::Cancelled)
    );
    Ok(())
}

#[tokio::test]
async fn kill_resolves_a_session_number_in_the_callers_project() -> Result<()> {
    let seats = Seats::open().await?;
    seats
        .client()
        .execute(
            "UPDATE sessions SET seq_num = 4242 WHERE id = $1",
            &[&seats.child],
        )
        .await?;
    let request = KillRequest {
        session_id: Some("#4242"),
        ..KILL
    };
    assert_eq!(
        seats.kill(Some(seats.spawner), request).await,
        admitted(seats.run, KillStatus::Cancelled)
    );
    Ok(())
}

#[tokio::test]
async fn kill_reports_an_unknown_session_and_a_session_without_a_run() -> Result<()> {
    let seats = Seats::open().await?;
    let idle = seats.spawner.to_string();
    for (reference, error) in [
        (
            "no-such-session",
            "Session 'no-such-session' not found".to_owned(),
        ),
        (idle.as_str(), format!("No agent found for session {idle}")),
    ] {
        let request = KillRequest {
            session_id: Some(reference),
            ..KILL
        };
        assert_eq!(
            seats.kill(Some(seats.spawner), request).await,
            refused(&error)
        );
    }
    assert_eq!(
        seats.kill(Some(seats.spawner), KILL).await,
        refused(&format!("No agent found for session {idle}")),
        "the caller's own session"
    );
    Ok(())
}

/// A given run id is never replaced by the session, even when it is empty.
#[tokio::test]
async fn kill_reports_a_missing_malformed_or_empty_run_id() -> Result<()> {
    let seats = Seats::open().await?;
    let missing = Uuid::new_v4().to_string();
    let child = seats.child.to_string();
    for run_id in [missing.as_str(), "not-a-run", ""] {
        let request = KillRequest {
            run_id: Some(run_id),
            session_id: Some(&child),
            ..KILL
        };
        assert_eq!(
            seats.kill(Some(seats.child), request).await,
            refused(&format!("Agent run {run_id} not found"))
        );
    }
    Ok(())
}

#[tokio::test]
async fn kill_refuses_a_stranger_before_the_success_rule() -> Result<()> {
    let seats = Seats::open().await?;
    let (run, child) = (seats.run.to_string(), seats.child.to_string());
    for (run_id, session_id) in [(Some(run.as_str()), None), (None, Some(child.as_str()))] {
        let request = KillRequest {
            run_id,
            session_id,
            status: Some("success"),
            ..KILL
        };
        assert_eq!(
            seats.kill(Some(seats.stranger), request).await,
            not_owned(seats.run),
            "{run_id:?} {session_id:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn kill_allows_success_only_for_the_runs_own_session() -> Result<()> {
    let seats = Seats::open().await?;
    let run = seats.run.to_string();
    let request = KillRequest {
        run_id: Some(&run),
        status: Some("success"),
        ..KILL
    };
    assert_eq!(
        seats.kill(Some(seats.child), request).await,
        admitted(seats.run, KillStatus::Success)
    );
    for caller in [None, Some(seats.spawner)] {
        assert_eq!(
            seats.kill(caller, request).await,
            refused("status='success' is only allowed for self-termination"),
            "{caller:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn kill_defaults_to_cancelled_for_others_and_keeps_a_given_status() -> Result<()> {
    let seats = Seats::open().await?;
    let pending = seats.run(None, "pending", 100).await?;
    for (caller, run, status, expected) in [
        (None, seats.run, None, KillStatus::Cancelled),
        (Some(seats.spawner), seats.run, None, KillStatus::Cancelled),
        (Some(seats.spawner), pending, None, KillStatus::Cancelled),
        (
            Some(seats.spawner),
            seats.run,
            Some("error"),
            KillStatus::Error,
        ),
        (
            Some(seats.child),
            seats.run,
            Some("error"),
            KillStatus::Error,
        ),
        (
            Some(seats.child),
            seats.run,
            Some("cancelled"),
            KillStatus::Cancelled,
        ),
    ] {
        let run_id = run.to_string();
        let request = KillRequest {
            run_id: Some(&run_id),
            status,
            ..KILL
        };
        assert_eq!(
            seats.kill(caller, request).await,
            admitted(run, expected),
            "{caller:?} {status:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_definition_failure_admits_neither_request() -> Result<()> {
    let seats = Seats::open().await?;
    let root = seats.session(None, 0, PLAIN).await?;
    let caller = Some(seats.session(Some(root), 1, BROKEN).await?);
    let run = seats.run.to_string();
    let stop = seats.stop(caller, &run).await;
    assert!(
        matches!(&stop, Err(error) if error.contains(STORE_DOWN)),
        "{stop:?}"
    );
    let request = KillRequest {
        run_id: Some(&run),
        ..KILL
    };
    let kill = seats.kill(caller, request).await;
    assert!(
        matches!(&kill, Err(error) if error.contains(STORE_DOWN)),
        "{kill:?}"
    );
    Ok(())
}
