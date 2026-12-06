//! Native `POST /api/runtime/handshake` for a maintenance capability (O59): a maintenance child
//! renews its own live execution. Python's handshake always tries a first issuance here and
//! refuses, so the rules below are ruled behavior, not a recorded Python answer.
//!
//! - One unrevoked, unexpired maintenance binding that matches the claims rotates. While its
//!   predecessor drains, the successor is reused. Anything else answers 403
//!   `credential_issuance_failed` and writes nothing: the handshake never issues a first binding.
//! - `rotate_principal_if_generation` does not check, under its lock, that the execution can
//!   still log in or that the binding is the one the handshake matched. The binding states are
//!   read again after it returns. A failed check revokes the successor, cancels the rotation and
//!   answers the same 403, with no token or DSN in the body and no retry.
//!
//! A change between the precheck and the rotation is driven by the execution's advisory lock, as
//! in `handshake_managed`. A failure inside the compensation is driven by a trigger on the test's
//! own `principal_bindings`.

use std::fs;

use anyhow::{Result, anyhow, ensure};
use axum::http::StatusCode;
use gobby_core::admission::AgentClaims;
use gobby_core::grant::PrincipalKind;
use gobby_runtime::RuntimeFamily;
use gobby_runtime::managed::{IssueRequest, MaintenanceRequest, OwnerKind};
use serde_json::{Value, json};
use uuid::Uuid;

use super::common::{TestDb, claims as family_claims, database_case, unix_now};
use super::handshake_managed::{
    Row, Seat, agent_request, answered, bindings, bootstrap_path, claimed_body, direct,
    expected_expiry, expiry, granted, hold_execution_lock, manager, parked_waiters, redacted,
    release_execution_lock, seat,
};

type Answer = (StatusCode, Option<String>, Value);

/// The predecessor before any rotation.
const LIVE: Row = (1, false, false, false);
/// The predecessor once a rotation marked it for drain.
const DRAINING: Row = (1, false, true, true);
/// The successor once the compensation revoked it.
const SUCCESSOR_REVOKED: Row = (2, true, true, false);

// ---------------------------------------------------------------------------------------------
// Fixtures

/// The verified claims `issue_maintenance_api_token` mints: the execution is both the owner and
/// the session.
fn maintenance_claims(seat: &Seat, execution: Uuid) -> AgentClaims {
    let now = unix_now();
    AgentClaims {
        kind: "maintenance".into(),
        session_id: execution.to_string(),
        project_id: seat.project.to_string(),
        machine_id: seat.machine.to_string(),
        agent_run_id: None,
        managed_execution_id: Some(execution.to_string()),
        iat: now,
        exp: now + 600,
    }
}

/// Generation 1 of a new maintenance execution, issued as the launch path issues it.
async fn launched(db: &TestDb, seat: &Seat) -> Result<(Uuid, AgentClaims)> {
    let execution = Uuid::new_v4();
    manager(db, seat)?
        .issue_maintenance(MaintenanceRequest {
            managed_execution_id: execution,
            project_id: seat.project,
            expires_at: expiry(30),
            code_overlay_project_id: None,
        })
        .await
        .map_err(|error| anyhow!("issuing the maintenance binding failed: {error}"))?;
    Ok((execution, maintenance_claims(seat, execution)))
}

/// The answer to a maintenance handshake the runtime family claims.
async fn renew(family: &RuntimeFamily, claims: &AgentClaims, body: &Value) -> Answer {
    let (parts, _) = agent_request(claims, body).into_parts();
    assert!(
        family_claims(family, &parts),
        "the runtime family claims a maintenance handshake"
    );
    answered(family, agent_request(claims, body)).await
}

/// A refusal's whole body, so no token or DSN can be in it.
fn assert_refused(answer: &Answer, case: &str) {
    let (status, _, body) = answer;
    assert_eq!(
        (*status, redacted(body)),
        (
            StatusCode::FORBIDDEN,
            json!({
                "code": "credential_issuance_failed",
                "error": "credential_issuance_failed",
                "message": "credential issuance failed",
            })
        ),
        "{case}"
    );
}

/// Runs `sql` with the execution as `$1` against the test's auth schema, named `{auth}`.
pub(super) async fn change(db: &TestDb, sql: &str, execution: Uuid) -> Result<()> {
    let sql = sql.replace("{auth}", &format!("\"{}\"", db.auth));
    let changed = db.admin().execute(&sql, &[&execution]).await?;
    ensure!(changed == 1, "the fixture changes one binding: {changed}");
    Ok(())
}

async fn disable_login(db: &TestDb, execution: Uuid) -> Result<()> {
    db.admin()
        .batch_execute(&format!(
            "ALTER ROLE \"gobby_mnt_{}_1\" NOLOGIN",
            execution.simple()
        ))
        .await?;
    Ok(())
}

/// Runs `body` (PL/pgSQL) before each update of a binding that satisfies `when`.
async fn on_binding_update(db: &TestDb, when: &str, body: &str) -> Result<()> {
    let auth = &db.auth;
    db.admin()
        .batch_execute(&format!(
            "CREATE FUNCTION \"{auth}\".test_binding_fault() RETURNS trigger LANGUAGE plpgsql \
             AS $fault$ BEGIN {body} END $fault$; \
             CREATE TRIGGER test_binding_fault BEFORE UPDATE ON \"{auth}\".principal_bindings \
             FOR EACH ROW WHEN ({when}) EXECUTE FUNCTION \"{auth}\".test_binding_fault()"
        ))
        .await?;
    Ok(())
}

/// The handshake's answer when `interruption` runs after its precheck, while its rotation waits
/// on the execution's lock.
async fn renew_interrupted(
    db: &TestDb,
    seat: &Seat,
    (execution, claims): (Uuid, &AgentClaims),
    interruption: impl AsyncFnOnce() -> Result<()>,
) -> Result<Answer> {
    hold_execution_lock(db, execution).await?;
    let body = claimed_body(claims);
    let (answer, parked) = tokio::join!(renew(&seat.family, claims, &body), async {
        let parked = parked_waiters(db, execution, 1).await;
        let interrupted = interruption().await;
        release_execution_lock(db, execution).await?;
        interrupted?;
        parked
    });
    assert_eq!(parked?, 1, "the rotation parks on the execution's lock");
    Ok(answer)
}

/// What a binding is authority for, which a rotation must copy.
#[derive(Debug, PartialEq)]
struct Identity {
    owner_kind: String,
    agent_run: Option<Uuid>,
    session: Option<Uuid>,
    project: Uuid,
    machine: Uuid,
    overlay: Option<Uuid>,
}

async fn identities(db: &TestDb, execution: Uuid) -> Result<Vec<Identity>> {
    let rows = db
        .admin()
        .query(
            &format!(
                "SELECT owner_kind, agent_run_id, session_id, project_id, issuing_machine_id, \
                 code_overlay_project_id FROM \"{}\".principal_bindings \
                 WHERE managed_execution_id = $1 ORDER BY credential_generation",
                db.auth
            ),
            &[&execution],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(Identity {
                owner_kind: row.try_get(0)?,
                agent_run: row.try_get(1)?,
                session: row.try_get(2)?,
                project: row.try_get(3)?,
                machine: row.try_get(4)?,
                overlay: row.try_get(5)?,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Rotate, reuse, refuse

#[tokio::test]
async fn maintenance_handshake_rotates_its_own_live_generation() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;

        let answer = renew(&seat.family, &claims, &claimed_body(&claims)).await;
        let grant = granted(&seat, &answer)?;
        assert_eq!(grant.principal.kind, PrincipalKind::Maintenance);
        assert_eq!(grant.principal.machine_id, seat.machine.to_string());
        assert_eq!(grant.principal.project_id, seat.project.to_string());
        assert_eq!(grant.principal.execution_id, Some(execution.to_string()));
        assert_eq!(
            grant.principal.session_id, None,
            "a maintenance grant names no session, or its holder refuses it"
        );
        let postgres = direct(&grant)?;
        assert_eq!(postgres.generation, 2, "the live generation rotates once");
        assert_eq!(
            grant.expires_at,
            expected_expiry(grant.issued_at, claims.exp, postgres.valid_until),
            "the grant is bounded by the token's expiry"
        );
        let bootstrap: Value =
            serde_json::from_slice(&fs::read(bootstrap_path(seat.home.path(), execution))?)?;
        assert_eq!(bootstrap["role_name"], postgres.role.as_str());
        // DSNs carry role passwords: compared without printing either side.
        assert!(
            bootstrap["database_url"] == postgres.dsn.as_str(),
            "the DSN is the successor bootstrap's"
        );
        assert_eq!(
            bindings(db, execution).await?,
            vec![DRAINING, (2, false, false, false)],
            "the predecessor drains and the successor is current"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn maintenance_drain_reuses_matching_successor() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;
        let body = claimed_body(&claims);

        let rotated = direct(&granted(&seat, &renew(&seat.family, &claims, &body).await)?)?;
        let reused = direct(&granted(&seat, &renew(&seat.family, &claims, &body).await)?)?;
        assert_eq!(
            (reused.generation, &reused.role, reused.valid_until),
            (2, &rotated.role, rotated.valid_until),
            "the successor is reused while its predecessor drains"
        );
        // DSNs carry role passwords: compared without printing either side.
        assert!(
            reused.dsn == rotated.dsn,
            "the reused DSN is the successor's"
        );
        assert_eq!(
            bindings(db, execution).await?,
            vec![DRAINING, (2, false, false, false)],
            "reuse writes nothing"
        );
        Ok(())
    })
    .await
}

/// The execution is torn down after its token was admitted.
#[tokio::test]
async fn revocation_after_admission_cannot_reissue_maintenance_authority() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;
        let revoked = manager(db, &seat)?
            .revoke(execution, None, "teardown")
            .await
            .map_err(|error| anyhow!("revoking the maintenance binding failed: {error}"))?;
        ensure!(revoked.completed, "the teardown completes");

        let answer = renew(&seat.family, &claims, &claimed_body(&claims)).await;
        assert_refused(&answer, "a revoked execution");
        assert_eq!(
            bindings(db, execution).await?,
            vec![(1, true, true, false)],
            "the revoked execution gets no new binding"
        );
        Ok(())
    })
    .await
}

/// No live binding: none at all, an expired one, which the rotation SQL alone would accept, and
/// one whose role cannot log in.
#[tokio::test]
async fn maintenance_without_binding_refuses_without_issuing() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let claims = maintenance_claims(&seat, Uuid::new_v4());
        let answer = renew(&seat.family, &claims, &claimed_body(&claims)).await;
        assert_refused(&answer, "no binding");
        assert_eq!(
            db.binding_count().await?,
            0,
            "first issuance is the launch's"
        );

        let (expired, claims) = launched(db, &seat).await?;
        change(
            db,
            "UPDATE {auth}.principal_bindings SET issued_at = now() - interval '2 hours', \
             expires_at = now() - interval '1 hour' WHERE managed_execution_id = $1",
            expired,
        )
        .await?;
        let answer = renew(&seat.family, &claims, &claimed_body(&claims)).await;
        assert_refused(&answer, "an expired binding");
        assert_eq!(
            bindings(db, expired).await?,
            vec![LIVE],
            "expired: no write"
        );

        let (disabled, claims) = launched(db, &seat).await?;
        disable_login(db, disabled).await?;
        let answer = renew(&seat.family, &claims, &claimed_body(&claims)).await;
        assert_refused(&answer, "a role that cannot log in");
        assert_eq!(
            bindings(db, disabled).await?,
            vec![LIVE],
            "NOLOGIN: no write"
        );
        Ok(())
    })
    .await
}

/// `issue_for_agent`'s body check (handshake.py:161-166) holds for maintenance too.
#[tokio::test]
async fn maintenance_body_machine_or_project_mismatch_403() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;
        for field in ["machine_id", "project_id"] {
            let mut body = claimed_body(&claims);
            body[field] = json!(Uuid::new_v4().to_string());
            let (status, _, body) = renew(&seat.family, &claims, &body).await;
            assert_eq!(
                (status, redacted(&body)),
                (
                    StatusCode::FORBIDDEN,
                    json!({
                        "code": "claims_mismatch",
                        "error": "claims_mismatch",
                        "message": "body machine_id/project_id must equal verified claims",
                    })
                ),
                "{field}"
            );
        }
        assert_eq!(
            bindings(db, execution).await?,
            vec![LIVE],
            "nothing written"
        );
        Ok(())
    })
    .await
}

/// A binding that is not the claims' own maintenance authority refuses with no write. A renewal
/// keeps every identity column, whatever the body asks for.
#[tokio::test]
async fn maintenance_never_widens_authority() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;

        let tool = Uuid::new_v4();
        manager(db, &seat)?
            .issue(IssueRequest {
                managed_execution_id: tool,
                owner_kind: OwnerKind::ToolChat,
                session_id: seat.session,
                agent_run_id: None,
                expires_at: expiry(30),
                requested_project_path: None,
            })
            .await
            .map_err(|error| anyhow!("issuing the tool binding failed: {error}"))?;
        let claims = maintenance_claims(&seat, tool);
        let answer = renew(&seat.family, &claims, &claimed_body(&claims)).await;
        assert_refused(&answer, "a binding of another owner kind");
        assert_eq!(
            bindings(db, tool).await?,
            vec![LIVE],
            "owner kind: no write"
        );

        for column in ["project_id", "issuing_machine_id"] {
            let (execution, claims) = launched(db, &seat).await?;
            change(
                db,
                &format!(
                    "UPDATE {{auth}}.principal_bindings SET {column} = gen_random_uuid() \
                     WHERE managed_execution_id = $1"
                ),
                execution,
            )
            .await?;
            let answer = renew(&seat.family, &claims, &claimed_body(&claims)).await;
            assert_refused(&answer, column);
            assert_eq!(
                bindings(db, execution).await?,
                vec![LIVE],
                "{column}: no write"
            );
        }

        let (execution, claims) = launched(db, &seat).await?;
        change(
            db,
            "UPDATE {auth}.principal_bindings SET code_overlay_project_id = gen_random_uuid() \
             WHERE managed_execution_id = $1",
            execution,
        )
        .await?;
        let mut body = claimed_body(&claims);
        body["code_overlay_project_id"] = json!(Uuid::new_v4().to_string());
        let grant = granted(&seat, &renew(&seat.family, &claims, &body).await)?;
        let identities = identities(db, execution).await?;
        let [predecessor, successor] = identities.as_slice() else {
            panic!("one rotation leaves two bindings: {identities:?}");
        };
        assert_eq!(successor, predecessor, "the successor copies the identity");
        assert_eq!(successor.owner_kind, "maintenance");
        assert_eq!(
            grant.principal.code_overlay_project_id,
            successor.overlay.map(|overlay| overlay.to_string()),
            "the grant names the binding's overlay, never the body's"
        );
        assert_eq!(grant.principal.session_id, None, "nor the body's session");
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// The check after the rotation

/// The successor can log in, so the execution as a whole still reads login-capable: the
/// predecessor's own role is what shows the lost capability.
#[tokio::test]
async fn maintenance_capability_lost_between_precheck_and_rotation() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;
        let bootstrap = fs::read(bootstrap_path(seat.home.path(), execution))?;

        let answer = renew_interrupted(db, &seat, (execution, &claims), async || {
            disable_login(db, execution).await
        })
        .await?;
        assert_refused(&answer, "the predecessor's role lost its login");
        assert_eq!(
            bindings(db, execution).await?,
            vec![LIVE, SUCCESSOR_REVOKED],
            "the successor is revoked and the predecessor's drain marks are cleared"
        );
        assert!(
            fs::read(bootstrap_path(seat.home.path(), execution))? == bootstrap,
            "the predecessor's bootstrap is in place"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn maintenance_binding_changed_between_precheck_and_rotation() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;

        let answer = renew_interrupted(db, &seat, (execution, &claims), async || {
            change(
                db,
                "UPDATE {auth}.principal_bindings SET project_id = gen_random_uuid() \
                 WHERE managed_execution_id = $1",
                execution,
            )
            .await
        })
        .await?;
        assert_refused(&answer, "the binding moved to another project");
        assert_eq!(
            bindings(db, execution).await?,
            vec![LIVE, SUCCESSOR_REVOKED],
            "the successor is revoked and the predecessor's drain marks are cleared"
        );
        Ok(())
    })
    .await
}

/// A predecessor that a teardown revoked by the time of the check stays revoked.
#[tokio::test]
async fn maintenance_deactivated_after_rotation_compensates() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;
        on_binding_update(
            db,
            "NEW.credential_generation = 1 AND OLD.predecessor_drain_deadline IS NULL \
             AND NEW.predecessor_drain_deadline IS NOT NULL",
            "NEW.revoked_at := clock_timestamp(); RETURN NEW;",
        )
        .await?;

        let answer = renew(&seat.family, &claims, &claimed_body(&claims)).await;
        assert_refused(&answer, "the predecessor was revoked after the rotation");
        assert_eq!(
            bindings(db, execution).await?,
            vec![(1, true, true, true), SUCCESSOR_REVOKED],
            "the execution keeps no live binding"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn maintenance_reread_failure_revoke_fails() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;
        on_binding_update(
            db,
            "NEW.credential_generation = 2 AND NEW.revoked_at IS NOT NULL",
            "RAISE EXCEPTION 'test: the successor cannot be revoked';",
        )
        .await?;

        let answer = renew_interrupted(db, &seat, (execution, &claims), async || {
            disable_login(db, execution).await
        })
        .await?;
        assert_refused(&answer, "the successor's revocation failed");
        assert_eq!(
            bindings(db, execution).await?,
            vec![DRAINING, (2, false, false, false)],
            "the cancel does nothing while the successor is unrevoked, and nothing is retried"
        );
        Ok(())
    })
    .await
}

/// The revoke's SQL commits and its file cleanup fails, so `revoke` answers an error for a
/// successor that is already revoked. The cancel still runs, and the predecessor stays live.
#[tokio::test]
async fn maintenance_reread_failure_revoke_cleanup_fails() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;
        let retry_record =
            bootstrap_path(seat.home.path(), execution).with_file_name("revocation-retry.json");
        fs::create_dir(&retry_record)?;

        let answer = renew_interrupted(db, &seat, (execution, &claims), async || {
            disable_login(db, execution).await
        })
        .await?;
        assert_refused(&answer, "the revocation's file cleanup failed");
        assert_eq!(
            bindings(db, execution).await?,
            vec![LIVE, SUCCESSOR_REVOKED],
            "the cancel clears the predecessor's drain marks"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn maintenance_reread_failure_cancel_fails() -> Result<()> {
    database_case(async |db| {
        let seat = seat(db).await?;
        let (execution, claims) = launched(db, &seat).await?;
        on_binding_update(
            db,
            "NEW.credential_generation = 1 AND OLD.revocation_requested_at IS NOT NULL \
             AND NEW.revocation_requested_at IS NULL",
            "RAISE EXCEPTION 'test: the rotation cannot be cancelled';",
        )
        .await?;

        let answer = renew_interrupted(db, &seat, (execution, &claims), async || {
            disable_login(db, execution).await
        })
        .await?;
        assert_refused(&answer, "the rotation's cancel failed");
        assert_eq!(
            bindings(db, execution).await?,
            vec![DRAINING, SUCCESSOR_REVOKED],
            "the predecessor stays marked for drain"
        );
        Ok(())
    })
    .await
}
