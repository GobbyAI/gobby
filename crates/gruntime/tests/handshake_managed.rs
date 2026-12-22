//! Native `POST /api/runtime/handshake` for managed callers, held to Python:
//! `HandshakeService.issue_for_agent` (src/gobby/runtime_grants/handshake.py:148-178, :206-230),
//! `issue_grant_postgres` and `_issue_managed_with_retry` (src/gobby/runner_init/servers.py:421-574)
//! and the route (src/gobby/servers/routes/runtime_handshake.py:180-244).
//!
//! - An Agent caller's handshake is the runtime family's (R25): it issues when the execution has
//!   no live binding, rotates a live one, and reuses the current binding while its predecessor
//!   drains (tests/runner_init/test_grant_issuance.py:196-318).
//! - A lost rotation race is retried after Python's backoff (0.25, 0.5 and 1.0 seconds, then a
//!   final attempt) and reuses the winner. Every attempt lost answers 403
//!   `credential_issuance_failed` after at least 1750 ms.
//! - A pool outage is transient, as `_transient_rotation_failure` reads `is_pool_unavailable`.
//! - The factory branches (R11, R31): no service answers 503 detail, a pool outage while the
//!   signing context is read answers 503 "Hub temporarily unavailable", and any other signing
//!   context failure answers the app's 500.
//! - Python's issuance runs synchronously in a worker thread, so a client that goes away never
//!   cancels it: a request dropped after the successor is minted still runs the rollback (R28).
//!
//! The interleavings are driven by the execution's advisory lock, which
//! `rotate_principal_if_generation` takes first (migration 466 line 283): the admin connection
//! holds it, the handler parks on the rotation statement, and the waiter is observed in `pg_locks`
//! before the lock is released. Every wait is bounded.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail, ensure};
use axum::body::Body;
use axum::http::header::CACHE_CONTROL;
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::grant::presentation::{PresentationContext, verify_static};
use gobby_core::grant::{GrantBundle, PostgresCapability, PrincipalKind, deployment_token};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_runtime::RuntimeFamily;
use gobby_runtime::managed::{
    IssueRequest, ManagedCredentials, OwnerKind, ROTATION_RETRY_DELAYS, ReuseRequest,
    issue_managed_with_retry, write_grant_file,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::common::{
    EPOCH, HANDSHAKE_PATH, SECRET, TestDb, call, claims as family_claims, daemon_home,
    database_case, json_body, unix_now, vector_case,
};
use super::vectors_a1::{grant_rewrite_vector, launch_grant};

/// How long a test waits for the handler to park on the advisory lock, or for a detached
/// rollback to land. A wait that runs out fails by assertion.
const PARK_WAIT: Duration = Duration::from_secs(5);
const SETTLE_WAIT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);

// ---------------------------------------------------------------------------------------------
// Fixtures

/// One seeded deployment: the machine, project and managed owner, the daemon home and the
/// family over a pool wide enough for concurrent handshakes.
pub(super) struct Seat {
    pub(super) machine: Uuid,
    pub(super) project: Uuid,
    pub(super) session: Uuid,
    pub(super) run: Uuid,
    pub(super) home: tempfile::TempDir,
    token: String,
    pub(super) family: RuntimeFamily,
}

pub(super) async fn seat(db: &TestDb) -> Result<Seat> {
    let (machine, project, session, run) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let home = daemon_home(machine, &db.url)?;
    let token = deployment_token(home.path());
    db.seed_machine(machine).await?;
    db.seed_project(project).await?;
    db.seed_deployment(&token).await?;
    db.publish(&token, &vector_case("loopback_direct")?["values"])
        .await?;
    db.seed_managed_owner(machine, project, session, run)
        .await?;
    let family = RuntimeFamily::new(wide_pool(&db.url)?, home.path().to_owned());
    Ok(Seat {
        machine,
        project,
        session,
        run,
        home,
        token,
        family,
    })
}

fn wide_pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 8,
            application_name: "gobby-gdaemon-handshake-managed-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

/// A pool whose every connection attempt is refused.
fn unreachable_pool(acquire_timeout: Duration) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-handshake-managed-outage".into(),
                acquire_timeout,
            },
        )
        .expect("a lazy pool"),
    )
}

/// `<gobby home>/runtime/managed-executions` (runner_init/storage.py:218-222).
fn runtime_root(home: &Path) -> PathBuf {
    home.join("runtime").join("managed-executions")
}

pub(super) fn bootstrap_path(home: &Path, execution: Uuid) -> PathBuf {
    runtime_root(home)
        .join(execution.to_string())
        .join("bootstrap.json")
}

/// The test's own manager over the seat's hub and runtime root, for fixtures only.
pub(super) fn manager(db: &TestDb, seat: &Seat) -> Result<ManagedCredentials> {
    Ok(ManagedCredentials::new(
        wide_pool(&db.url)?,
        db.url.clone(),
        seat.machine,
        runtime_root(seat.home.path()),
    ))
}

pub(super) fn expiry(minutes: u64) -> SystemTime {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    UNIX_EPOCH + Duration::from_secs(now + minutes * 60)
}

/// Generation 1 for the seat's run, through the native `issue`.
pub(super) async fn issue_first(db: &TestDb, seat: &Seat) -> Result<()> {
    manager(db, seat)?
        .issue(IssueRequest {
            managed_execution_id: seat.run,
            owner_kind: OwnerKind::AgentRun,
            session_id: seat.session,
            agent_run_id: Some(seat.run),
            expires_at: expiry(30),
            requested_project_path: None,
        })
        .await
        .map_err(|error| anyhow!("issuing generation 1 failed: {error}"))?;
    Ok(())
}

/// The verified claims of a seat's agent_run capability. The kind is empty, as for a token whose
/// payload names none: Python derives `agent_run` from the run id (handshake.py:168).
pub(super) fn run_claims(seat: &Seat, lifetime: i64) -> AgentClaims {
    let now = unix_now();
    AgentClaims {
        kind: String::new(),
        session_id: seat.session.to_string(),
        project_id: seat.project.to_string(),
        machine_id: seat.machine.to_string(),
        agent_run_id: Some(seat.run.to_string()),
        managed_execution_id: None,
        iat: now,
        exp: now + lifetime,
    }
}

/// The verified claims of a tool_chat capability for `execution` in the seat's session.
pub(super) fn tool_claims(seat: &Seat, execution: Uuid, lifetime: i64) -> AgentClaims {
    let now = unix_now();
    AgentClaims {
        kind: "tool_chat".into(),
        session_id: seat.session.to_string(),
        project_id: seat.project.to_string(),
        machine_id: seat.machine.to_string(),
        agent_run_id: None,
        managed_execution_id: Some(execution.to_string()),
        iat: now,
        exp: now + lifetime,
    }
}

/// The body a seat sends: its own machine and project, and a session the handshake ignores.
pub(super) fn claimed_body(claims: &AgentClaims) -> Value {
    json!({
        "machine_id": claims.machine_id,
        "project_id": claims.project_id,
        "session_id": Uuid::new_v4().to_string(),
    })
}

pub(super) fn agent_request(claims: &AgentClaims, body: &Value) -> Request<Body> {
    caller_request(Caller::Agent(claims.clone()), body)
}

pub(super) fn caller_request(caller: Caller, body: &Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(HANDSHAKE_PATH)
        .header("content-type", "application/json")
        .extension(Admission::Admitted(caller))
        .body(Body::from(body.to_string()))
        .expect("a static handshake request is valid")
}

async fn handshake(
    family: &RuntimeFamily,
    claims: &AgentClaims,
) -> (StatusCode, Option<String>, Value) {
    answered(family, agent_request(claims, &claimed_body(claims))).await
}

/// The answer to an admitted renewal of `claims` that sends `body`, or the seat's own body.
pub(super) async fn renewal_handshake(
    family: &RuntimeFamily,
    claims: &AgentClaims,
    body: Option<Value>,
) -> (StatusCode, Option<String>, Value) {
    let body = body.unwrap_or_else(|| claimed_body(claims));
    answered(
        family,
        caller_request(Caller::AgentRenewal(claims.clone()), &body),
    )
    .await
}

pub(super) async fn answered(
    family: &RuntimeFamily,
    request: Request<Body>,
) -> (StatusCode, Option<String>, Value) {
    let response = call(family, request).await;
    let status = response.status();
    let cache = response
        .headers()
        .get(CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    (status, cache, json_body(response).await)
}

/// A body fit to print in a failed assertion: an issued grant carries a role password, so a
/// grant answer prints as a placeholder.
pub(super) fn redacted(body: &Value) -> Value {
    if body.get("grant").is_some() {
        json!({"grant": "<issued grant redacted>"})
    } else {
        body.clone()
    }
}

/// The managed Postgres capability a grant carries.
pub(super) struct Direct {
    pub(super) dsn: String,
    pub(super) role: String,
    pub(super) generation: i64,
    pub(super) valid_until: i64,
}

pub(super) fn direct(grant: &GrantBundle) -> Result<Direct> {
    let PostgresCapability::Direct {
        dsn,
        role_name,
        credential_generation,
        valid_until,
    } = &grant.capabilities.postgres
    else {
        bail!("a managed grant issues PostgresDirect");
    };
    Ok(Direct {
        dsn: dsn.clone(),
        role: role_name.clone(),
        generation: *credential_generation,
        valid_until: *valid_until,
    })
}

/// The grant of a 200 answer, verified under the seat's signing context.
pub(super) fn granted(
    seat: &Seat,
    answer: &(StatusCode, Option<String>, Value),
) -> Result<GrantBundle> {
    let (status, cache, body) = answer;
    ensure!(
        *status == StatusCode::OK,
        "the managed handshake answered {status}, code {}",
        body["code"]
    );
    ensure!(
        cache.as_deref() == Some("no-store"),
        "Cache-Control no-store"
    );
    ensure!(
        body["deployment_token"] == seat.token.as_str(),
        "deployment token"
    );
    ensure!(body["fencing_epoch"] == EPOCH, "fencing epoch");
    let grant: GrantBundle = serde_json::from_value(body["grant"].clone())?;
    let context = PresentationContext {
        token: &seat.token,
        fencing_epoch: EPOCH,
        signing_secret: SECRET.as_bytes(),
    };
    verify_static(&grant, &context, unix_now()).map_err(|rejection| anyhow!("{rejection:?}"))?;
    Ok(grant)
}

/// The bootstrap's `database_url`, `role_name` and `credential_generation`.
fn bootstrap(home: &Path, execution: Uuid) -> Result<(String, String, i64)> {
    let payload: Value = serde_json::from_slice(&fs::read(bootstrap_path(home, execution))?)?;
    let text = |key: &str| {
        payload[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("bootstrap {key}"))
    };
    Ok((
        text("database_url")?,
        text("role_name")?,
        payload["credential_generation"]
            .as_i64()
            .ok_or_else(|| anyhow!("bootstrap generation"))?,
    ))
}

/// One binding row: generation, revoked, revocation requested, drain deadline set.
pub(super) type Row = (i32, bool, bool, bool);

pub(super) async fn bindings(db: &TestDb, execution: Uuid) -> Result<Vec<Row>> {
    let rows = db
        .admin()
        .query(
            &format!(
                "SELECT credential_generation, revoked_at IS NOT NULL, \
                 revocation_requested_at IS NOT NULL, predecessor_drain_deadline IS NOT NULL \
                 FROM \"{}\".principal_bindings WHERE managed_execution_id = $1 \
                 ORDER BY credential_generation",
                db.auth
            ),
            &[&execution],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get(0)?,
                row.try_get(1)?,
                row.try_get(2)?,
                row.try_get(3)?,
            ))
        })
        .collect()
}

/// Python's grant TTL (handshake.py:222-229): an hour, bounded by the token's expiry unless
/// renewing, and by the credential's `valid_until`.
pub(super) fn expected_expiry(issued_at: i64, token_exp: i64, valid_until: i64) -> i64 {
    let ttl = 3600_i64
        .min((token_exp - issued_at).max(1))
        .min((valid_until - issued_at).max(1));
    issued_at + ttl
}

// ---------------------------------------------------------------------------------------------
// The advisory-lock interleaving

pub(super) async fn hold_execution_lock(db: &TestDb, execution: Uuid) -> Result<()> {
    db.admin()
        .execute(
            "SELECT pg_advisory_lock(hashtextextended($1::text, 0))",
            &[&execution.to_string()],
        )
        .await?;
    Ok(())
}

pub(super) async fn release_execution_lock(db: &TestDb, execution: Uuid) -> Result<()> {
    db.admin()
        .execute(
            "SELECT pg_advisory_unlock(hashtextextended($1::text, 0))",
            &[&execution.to_string()],
        )
        .await?;
    Ok(())
}

/// The most backends seen waiting on the execution's advisory lock until `wanted` wait or
/// [`PARK_WAIT`] runs out.
pub(super) async fn parked_waiters(db: &TestDb, execution: Uuid, wanted: i64) -> Result<i64> {
    let deadline = Instant::now() + PARK_WAIT;
    let mut most = 0;
    loop {
        let waiting: i64 = db
            .admin()
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                 AND classid = ((hashtextextended($1::text, 0) >> 32) & 4294967295)::oid \
                 AND objid = (hashtextextended($1::text, 0) & 4294967295)::oid \
                 AND objsubid = 1",
                &[&execution.to_string()],
            )
            .await?
            .try_get(0)?;
        most = most.max(waiting);
        if most >= wanted || Instant::now() >= deadline {
            return Ok(most);
        }
        tokio::time::sleep(POLL).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Issue, rotate, reuse

#[tokio::test]
async fn agent_run_issue_reuse_rotate() -> Result<()> {
    database_case(async |db| {
        for kind in [PrincipalKind::AgentRun, PrincipalKind::ToolChat] {
            let seat = seat(db).await?;
            let (execution, claims) = match kind {
                PrincipalKind::AgentRun => (seat.run, run_claims(&seat, 600)),
                _ => {
                    let execution = Uuid::new_v4();
                    (execution, tool_claims(&seat, execution, 600))
                }
            };

            let (parts, _) = agent_request(&claims, &claimed_body(&claims)).into_parts();
            assert!(
                family_claims(&seat.family, &parts),
                "{kind:?}: the runtime family claims an Agent caller's handshake (R25)"
            );

            // No live binding: issue generation 1.
            let issued = granted(&seat, &handshake(&seat.family, &claims).await)?;
            assert_eq!(issued.principal.kind, kind, "{kind:?}: the principal kind");
            assert_eq!(issued.principal.machine_id, seat.machine.to_string());
            assert_eq!(issued.principal.project_id, seat.project.to_string());
            assert_eq!(
                issued.principal.execution_id,
                Some(execution.to_string()),
                "{kind:?}: the execution is the run or the managed execution"
            );
            assert_eq!(
                issued.principal.session_id,
                Some(seat.session.to_string()),
                "{kind:?}: the session is the claims', never the body's"
            );
            assert_eq!(issued.principal.code_overlay_project_id, None);
            let first = direct(&issued)?;
            let (url, role, generation) = bootstrap(seat.home.path(), execution)?;
            assert_eq!(
                (first.generation, generation),
                (1, 1),
                "{kind:?}: generation 1 is issued and materialized"
            );
            // DSNs carry role passwords: compared without printing either side.
            assert!(
                first.dsn == url,
                "{kind:?}: the DSN is the bootstrap's database_url"
            );
            assert_eq!(first.role, role, "{kind:?}: the role is the bootstrap's");
            assert_eq!(
                issued.expires_at,
                expected_expiry(issued.issued_at, claims.exp, first.valid_until),
                "{kind:?}: the grant is bounded by the token's expiry"
            );
            assert_eq!(
                bindings(db, execution).await?,
                vec![(1, false, false, false)]
            );

            // A live, current binding: rotate to generation 2; generation 1 drains.
            let rotated = granted(&seat, &handshake(&seat.family, &claims).await)?;
            let second = direct(&rotated)?;
            let (url, role, generation) = bootstrap(seat.home.path(), execution)?;
            assert_eq!(
                (second.generation, generation),
                (2, 2),
                "{kind:?}: rotation"
            );
            assert!(
                second.dsn == url,
                "{kind:?}: the DSN is the successor bootstrap's"
            );
            assert_eq!(second.role, role, "{kind:?}: the role is the successor's");
            assert_ne!(
                second.role, first.role,
                "{kind:?}: the successor is a new role"
            );
            assert_eq!(
                bindings(db, execution).await?,
                vec![(1, false, true, true), (2, false, false, false)],
                "{kind:?}: the predecessor drains and the successor is current"
            );

            // While the predecessor drains: reuse generation 2, writing nothing.
            let reused = granted(&seat, &handshake(&seat.family, &claims).await)?;
            let third = direct(&reused)?;
            assert_eq!(
                (third.generation, third.role.as_str(), third.valid_until),
                (2, second.role.as_str(), second.valid_until),
                "{kind:?}: the current binding is reused during the drain"
            );
            assert!(
                third.dsn == second.dsn,
                "{kind:?}: the reused DSN is the current binding's"
            );
            assert_eq!(
                bindings(db, execution).await?,
                vec![(1, false, true, true), (2, false, false, false)],
                "{kind:?}: reuse writes nothing"
            );
        }
        Ok(())
    })
    .await
}

/// `issue_for_agent`'s refusals (handshake.py:161-170) and `issue_grant_postgres`'s identity
/// check (servers.py:538-542): 403 claims_mismatch, nothing issued.
#[tokio::test]
async fn agent_handshake_refusals_match_python() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let claims = run_claims(&seat, 600);
        let mismatch = "body machine_id/project_id must equal verified claims";
        let mut other_project = claimed_body(&claims);
        other_project["project_id"] = json!(Uuid::new_v4().to_string());
        let mut other_machine = claimed_body(&claims);
        other_machine["machine_id"] = json!(Uuid::new_v4().to_string());
        let session = AgentClaims {
            kind: "session".into(),
            ..claims.clone()
        };
        let unowned = AgentClaims {
            kind: "tool_chat".into(),
            agent_run_id: None,
            managed_execution_id: None,
            ..claims.clone()
        };
        let cases = [
            (&claims, other_project, mismatch),
            (&claims, other_machine, mismatch),
            (&session, claimed_body(&session), "capability token kind is not managed"),
            (
                &unowned,
                claimed_body(&unowned),
                "managed grant requires execution and session identity",
            ),
        ];
        for (claims, body, message) in cases {
            let response = call(&seat.family, agent_request(claims, &body)).await;
            let status = response.status();
            assert_eq!(
                (status, redacted(&json_body(response).await)),
                (
                    StatusCode::FORBIDDEN,
                    json!({"code": "claims_mismatch", "error": "claims_mismatch", "message": message})
                ),
                "{message}"
            );
        }
        assert_eq!(db.binding_count().await?, 0, "a refused handshake issues nothing");
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Retry

/// The harness the interleaving tests use: holding the execution's advisory lock parks the
/// native rotation on `rotate_principal_if_generation`, observably in `pg_locks`, and releasing
/// it lets the rotation finish.
#[tokio::test]
async fn native_rotation_parks_on_the_execution_lock() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        issue_first(db, &seat).await?;
        let manager = manager(db, &seat)?;
        let context = gobby_runtime::managed::RotationContext {
            signing: None,
            probe: &gobby_runtime::managed::NoProbe,
        };
        hold_execution_lock(db, seat.run).await?;
        let (rotated, parked) =
            tokio::join!(manager.rotate(seat.run, expiry(60), &context), async {
                let parked = parked_waiters(db, seat.run, 1).await;
                let released = release_execution_lock(db, seat.run).await;
                released.and(parked)
            });
        assert_eq!(parked?, 1, "the rotation parks on the execution's lock");
        let generation = rotated
            .map(|credential| credential.credential_generation)
            .map_err(|error| error.to_string());
        assert_eq!(generation, Ok(2), "the released rotation finishes");
        Ok(())
    })
    .await
}

/// Two handshakes race one rotation: both park on the execution's lock, one rotates, and the
/// other's rotation finds the generation moved (`CredentialRotationLostRaceError`), waits 250 ms
/// and reuses the winner's successor (servers.py:441-445).
#[tokio::test]
async fn lost_race_reuses_winner() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        issue_first(db, &seat).await?;
        let claims = run_claims(&seat, 600);

        hold_execution_lock(db, seat.run).await?;
        let (first, second, parked) = tokio::join!(
            handshake(&seat.family, &claims),
            handshake(&seat.family, &claims),
            async {
                let parked = parked_waiters(db, seat.run, 2).await;
                let released = release_execution_lock(db, seat.run).await;
                released.and(parked)
            },
        );
        let parked = parked?;

        let first = direct(&granted(&seat, &first)?)?;
        let second = direct(&granted(&seat, &second)?)?;
        assert!(parked >= 1, "a handshake parks on the rotation's lock");
        assert_eq!(
            (first.generation, first.role.as_str(), first.valid_until),
            (2, second.role.as_str(), second.valid_until),
            "both handshakes carry the one successor"
        );
        // DSNs carry role passwords: compared without printing either side.
        assert!(first.dsn == second.dsn, "both handshakes carry one DSN");
        let (url, role, generation) = bootstrap(seat.home.path(), seat.run)?;
        assert_eq!((first.role, 2), (role, generation));
        assert!(first.dsn == url, "the DSN is the successor bootstrap's");
        assert_eq!(
            bindings(db, seat.run).await?,
            vec![(1, false, true, true), (2, false, false, false)],
            "one rotation, no third generation"
        );
        Ok(())
    })
    .await
}

/// Every attempt loses (the owner ended, so `_rotate_if_generation` answers None and `rotate`
/// raises the lost race): three pauses of 0.25, 0.5 and 1.0 seconds, a final attempt, and the
/// generic 403 (servers.py:466-469, :562-574).
#[tokio::test]
async fn retry_exhaustion_credential_issuance_failed_after_1750ms() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        issue_first(db, &seat).await?;
        db.admin()
            .execute(
                &format!(
                    "UPDATE \"{}\".agent_runs SET status = 'success' WHERE id = $1",
                    db.schema
                ),
                &[&seat.run],
            )
            .await?;
        let claims = run_claims(&seat, 600);

        let started = Instant::now();
        let (status, _, body) = handshake(&seat.family, &claims).await;
        let elapsed = started.elapsed();
        assert_eq!(
            (status, redacted(&body)),
            (
                StatusCode::FORBIDDEN,
                json!({
                    "code": "credential_issuance_failed",
                    "error": "credential_issuance_failed",
                    "message": "credential issuance failed",
                })
            )
        );
        let backoff: Duration = ROTATION_RETRY_DELAYS.iter().sum();
        assert_eq!(backoff, Duration::from_millis(1750), "Python's backoff");
        assert!(
            elapsed >= backoff,
            "the refusal comes after the backoff, not after {elapsed:?}"
        );
        assert_eq!(
            bindings(db, seat.run).await?,
            vec![(1, false, false, false)],
            "a lost race writes nothing"
        );
        Ok(())
    })
    .await
}

/// `_transient_rotation_failure` retries a pool outage (`is_pool_unavailable`,
/// storage/hub/postgres_pool.py:114-141): a refused connection is retried through the whole
/// backoff, and the error is classified transient.
#[tokio::test]
async fn retry_treats_pool_unavailable_as_transient() {
    let root = tempfile::tempdir().expect("a runtime root");
    let credentials = Arc::new(ManagedCredentials::new(
        unreachable_pool(Duration::from_secs(1)),
        "postgresql://test@127.0.0.1:1/test".into(),
        Uuid::new_v4(),
        root.path().join("managed"),
    ));
    let request = ReuseRequest {
        managed_execution_id: Uuid::new_v4(),
        owner_kind: OwnerKind::AgentRun,
        session_id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
    };
    let started = Instant::now();
    let outcome = issue_managed_with_retry(credentials, request, expiry(60), None).await;
    let elapsed = started.elapsed();
    let Err(error) = outcome else {
        panic!("no hub, no credential");
    };
    assert!(error.is_transient(), "a pool outage is transient: {error}");
    assert!(
        elapsed >= Duration::from_millis(1750),
        "a pool outage is retried through the backoff, not refused after {elapsed:?}"
    );
}

/// A pool that cannot hand out a connection in time (`PoolTimeout`) is transient: the retry
/// outlasts it and issues once a connection frees.
#[tokio::test]
async fn retry_outlasts_pool_exhaustion() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let pool = Arc::new(Pool::build(
            &db.url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-handshake-managed-exhausted".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )?);
        // Both connections are held past the first attempt's acquire timeout and released
        // well inside the backoff (attempts wait 1 s each, with 0.25, 0.5 and 1.0 s between).
        let held = (pool.get().await?, pool.get().await?);
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            drop(held);
        });
        let credentials = Arc::new(ManagedCredentials::new(
            pool,
            db.url.clone(),
            seat.machine,
            runtime_root(seat.home.path()),
        ));
        let request = ReuseRequest {
            managed_execution_id: seat.run,
            owner_kind: OwnerKind::AgentRun,
            session_id: seat.session,
            project_id: seat.project,
        };
        let outcome = issue_managed_with_retry(credentials, request, expiry(60), None).await;
        release.await?;
        let generation = match &outcome {
            Ok(credential) => Ok(credential.credential_generation),
            Err(error) => Err(error.to_string()),
        };
        assert_eq!(generation, Ok(1), "the retry outlasts the pool timeout");
        assert_eq!(
            bindings(db, seat.run).await?,
            vec![(1, false, false, false)]
        );
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Cancellation

/// The request future is dropped while its rotation waits on the execution's lock. The rotation
/// still runs: the successor is minted, the launch grant refuses the rewrite (group and other
/// mode bits, R28's compensating row), and the rollback restores the predecessor bootstrap,
/// revokes the successor and cancels the rotation (managed_credentials.py:660-689).
#[tokio::test]
async fn dropped_request_still_compensates() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        issue_first(db, &seat).await?;
        let predecessor = fs::read(bootstrap_path(seat.home.path(), seat.run))?;
        let grant_path = runtime_root(seat.home.path())
            .join(seat.run.to_string())
            .join("grant.json");
        let mut launch = launch_grant(&grant_rewrite_vector()?)?;
        launch.principal.execution_id = Some(seat.run.to_string());
        write_grant_file(&grant_path, &launch, None)
            .map_err(|error| anyhow!("grant fixture: {error}"))?;
        fs::set_permissions(&grant_path, Permissions::from_mode(0o644))?;
        let grant_bytes = fs::read(&grant_path)?;
        let claims = run_claims(&seat, 600);

        hold_execution_lock(db, seat.run).await?;
        let mut request = Box::pin(handshake(&seat.family, &claims));
        let parked = tokio::select! {
            _ = &mut request => Ok(0),
            parked = parked_waiters(db, seat.run, 1) => parked,
        };
        drop(request);
        release_execution_lock(db, seat.run).await?;
        assert!(
            parked? >= 1,
            "the handshake reaches the rotation statement before it is dropped"
        );

        let deadline = Instant::now() + SETTLE_WAIT;
        // The rollback revokes the successor and clears the predecessor's marks in two statements.
        let rolled_back =
            |rows: &[Row]| rows.len() == 2 && rows[1].1 && rows[0] == (1, false, false, false);
        let settled = loop {
            let rows = bindings(db, seat.run).await?;
            if rolled_back(&rows) || Instant::now() >= deadline {
                break rows;
            }
            tokio::time::sleep(POLL).await;
        };
        assert_eq!(
            settled.len(),
            2,
            "the dropped request's successor was minted"
        );
        assert_eq!(
            (settled[0], settled[1].0, settled[1].1),
            ((1, false, false, false), 2, true),
            "the successor is revoked and the predecessor's drain marks are cleared"
        );
        assert!(
            fs::read(bootstrap_path(seat.home.path(), seat.run))? == predecessor,
            "the predecessor bootstrap is restored"
        );
        assert!(
            fs::read(&grant_path)? == grant_bytes,
            "the launch grant is untouched"
        );
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Factory branches (R11, R31)

/// A Gobby home with the machine identity and a bootstrap naming a hub nothing listens on.
fn offline_home(machine: Uuid) -> tempfile::TempDir {
    daemon_home(machine, "postgresql://test@127.0.0.1:1/test").expect("a daemon home")
}

fn offline_claims(machine: Uuid) -> AgentClaims {
    let now = unix_now();
    AgentClaims {
        kind: "agent_run".into(),
        session_id: Uuid::new_v4().to_string(),
        project_id: Uuid::new_v4().to_string(),
        machine_id: machine.to_string(),
        agent_run_id: Some(Uuid::new_v4().to_string()),
        managed_execution_id: None,
        iat: now,
        exp: now + 600,
    }
}

/// runtime_handshake.py:187-190: no service answers 503 detail before any claim is checked.
#[tokio::test]
async fn handshake_without_service_answers_detail_503() {
    let machine = Uuid::new_v4();
    let home = offline_home(machine);
    let family = RuntimeFamily::without_service(home.path().to_owned());
    let claims = offline_claims(machine);
    let response = call(&family, agent_request(&claims, &claimed_body(&claims))).await;
    let status = response.status();
    assert_eq!(
        (status, redacted(&json_body(response).await)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "handshake service unavailable"})
        )
    );
}

/// `factory()` raising on a pool outage reaches the app's handler (exception_handlers.py:74-134):
/// natively, reading the signing fence cannot acquire the pool.
#[tokio::test]
async fn handshake_factory_pool_outage_answers_hub_503() {
    let machine = Uuid::new_v4();
    let home = offline_home(machine);
    let family = RuntimeFamily::new(
        unreachable_pool(Duration::from_secs(1)),
        home.path().to_owned(),
    );
    let claims = offline_claims(machine);
    let response = call(&family, agent_request(&claims, &claimed_body(&claims))).await;
    let status = response.status();
    assert_eq!(
        (status, redacted(&json_body(response).await)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "Hub temporarily unavailable"})
        )
    );
}

/// `factory()` raising otherwise: the lease has no grant signing context (servers.py:690-695),
/// natively no `deployment_runtime` row, answers the app's 500 (R11).
#[tokio::test]
async fn handshake_factory_error_answers_internal_500() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        db.unseed_deployment(&seat.token).await?;
        let claims = run_claims(&seat, 600);
        let (status, _, body) = handshake(&seat.family, &claims).await;
        assert_eq!(
            (status, redacted(&body)),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"status": "error", "message": "Internal server error", "error_logged": true})
            )
        );
        assert_eq!(
            db.binding_count().await?,
            0,
            "the factory runs before any issuance"
        );
        Ok(())
    })
    .await
}

/// R2 (#27038 5341): the managed credential an agent handshake issues, and the grant over it,
/// follow `runtime_grant_lifetime_seconds` when the token outlives it.
#[tokio::test]
async fn managed_grant_follows_the_configured_lifetime() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        db.set_active_value(&seat.token, "runtime_grant_lifetime_seconds", &json!(900))
            .await?;
        let claims = run_claims(&seat, 7200);
        let before = unix_now();
        let issued = granted(&seat, &handshake(&seat.family, &claims).await)?;
        let after = unix_now();
        let credential = direct(&issued)?;
        assert!(
            (before + 900..=after + 900).contains(&credential.valid_until),
            "the managed credential lives the configured lifetime, got + {} s",
            credential.valid_until - issued.issued_at
        );
        assert!(
            issued.expires_at <= credential.valid_until,
            "the grant never outlives its credential: expires_at {}, issued_at {}, valid_until {}",
            issued.expires_at,
            issued.issued_at,
            credential.valid_until
        );
        // The grant is clamped to its credential, which was dated before the issue ran.
        assert_eq!(
            issued.expires_at,
            credential.valid_until.min(issued.issued_at + 900),
            "the grant lives the configured lifetime: expires_at {}, issued_at {}, valid_until {}",
            issued.expires_at,
            issued.issued_at,
            credential.valid_until
        );
        Ok(())
    })
    .await
}
