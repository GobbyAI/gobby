//! Native managed issuance and revocation through the auth-schema functions (D19), held to
//! Python's `ManagedCredentialManager` (src/gobby/storage/managed_credentials.py) and the rows
//! its tests pin: tests/storage/test_managed_credentials.py:74-186 and
//! tests/storage/test_managed_credential_recovery.py:311-341, :624-634 and :640-698. Each case
//! runs on an isolated schema rendered from the baseline, and the harness drops every role a
//! binding names.
//!
//! Failure messages never carry a DSN or a password.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use gobby_runtime::managed::{
    CredentialError, IssueRequest, MaintenanceRequest, ManagedCredential, ManagedCredentials,
    OwnerKind,
};
use serde_json::Value;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::common::{TestDb, database_case, parse_iso_utc, pool};

/// A whole-second expiry `minutes` from now, so the bootstrap's `isoformat()` has no fraction.
fn expiry(minutes: u64) -> SystemTime {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    UNIX_EPOCH + Duration::from_secs(now + minutes * 60)
}

fn manager(db: &TestDb, machine: Uuid, runtime_root: &Path) -> Result<ManagedCredentials> {
    Ok(ManagedCredentials::new(
        pool(&db.url)?,
        db.url.clone(),
        machine,
        runtime_root.to_path_buf(),
    ))
}

fn agent_run(execution: Uuid, session: Uuid, expires_at: SystemTime) -> IssueRequest<'static> {
    IssueRequest {
        managed_execution_id: execution,
        owner_kind: OwnerKind::AgentRun,
        session_id: session,
        agent_run_id: Some(execution),
        expires_at,
        requested_project_path: None,
    }
}

fn issued(result: Result<ManagedCredential, CredentialError>, pin: &str) -> ManagedCredential {
    match result {
        Ok(credential) => credential,
        Err(error) => panic!("issue must mint the principal as Python does ({pin}): {error:?}"),
    }
}

fn mode(path: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o7777)
}

/// One principal binding as the issuer wrote it.
#[derive(Debug, PartialEq)]
struct Binding {
    role_name: String,
    owner_kind: String,
    agent_run_id: Option<Uuid>,
    session_id: Option<Uuid>,
    project_id: Uuid,
    code_overlay_project_id: Option<Uuid>,
    issuing_machine_id: Uuid,
    expires_at: SystemTime,
    credential_generation: i32,
    revoked: bool,
    revocation_requested: bool,
}

async fn bindings(db: &TestDb, execution: Uuid) -> Result<Vec<Binding>> {
    let rows = db
        .admin()
        .query(
            &format!(
                "SELECT role_name::text, owner_kind, agent_run_id, session_id, project_id, \
                 code_overlay_project_id, issuing_machine_id, expires_at, credential_generation, \
                 revoked_at IS NOT NULL, revocation_requested_at IS NOT NULL \
                 FROM \"{}\".principal_bindings WHERE managed_execution_id = $1 \
                 ORDER BY credential_generation",
                db.auth
            ),
            &[&execution],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(Binding {
                role_name: row.try_get(0)?,
                owner_kind: row.try_get(1)?,
                agent_run_id: row.try_get(2)?,
                session_id: row.try_get(3)?,
                project_id: row.try_get(4)?,
                code_overlay_project_id: row.try_get(5)?,
                issuing_machine_id: row.try_get(6)?,
                expires_at: row.try_get(7)?,
                credential_generation: row.try_get(8)?,
                revoked: row.try_get(9)?,
                revocation_requested: row.try_get(10)?,
            })
        })
        .collect()
}

/// The audit events for `execution`: event type, role and generation.
async fn audit(db: &TestDb, execution: Uuid) -> Result<Vec<(String, String, i32)>> {
    let rows = db
        .admin()
        .query(
            &format!(
                "SELECT event_type, role_name::text, credential_generation \
                 FROM \"{}\".principal_audit_events WHERE managed_execution_id = $1 ORDER BY id",
                db.auth
            ),
            &[&execution],
        )
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
        .collect()
}

/// `rolcanlogin` for `role`, or `None` when the role does not exist.
async fn login_capable(db: &TestDb, role: &str) -> Result<Option<bool>> {
    let row = db
        .admin()
        .query_opt(
            "SELECT rolcanlogin FROM pg_roles WHERE rolname = $1",
            &[&role],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

async fn forced(db: &TestDb, execution: Uuid) -> Result<bool> {
    let row = db
        .admin()
        .query_one(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM \"{}\".forced_revocations \
                 WHERE managed_execution_id = $1)",
                db.auth
            ),
            &[&execution],
        )
        .await?;
    Ok(row.try_get(0)?)
}

/// A session as the scoped role, and the task that drives its connection.
async fn connect_as(dsn: &str) -> Result<(Client, tokio::task::JoinHandle<()>)> {
    let (client, connection) = tokio_postgres::connect(dsn, NoTls).await?;
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok((client, driver))
}

fn bootstrap_document(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

fn execution_root(runtime_root: &Path, execution: Uuid) -> PathBuf {
    runtime_root.join(execution.to_string())
}

/// Python's issue paths and the rows they leave: `issue` for an agent run
/// (test_managed_credentials.py:74-108) and `issue_maintenance` (:148-175). The role is
/// `gobby_agent_<hex>_1` or `gobby_mnt_<hex>_1`, LOGIN-capable; the binding and its `issue`
/// audit event follow `issue_principal` (migration 475) and `issue_maintenance_principal`
/// (baseline.sql:367-433); the bootstrap is 0600 in a 0700 directory and names the scoped DSN,
/// whose role logs in.
#[tokio::test]
async fn issue_matches_python_rows() -> Result<()> {
    database_case(async |db| {
        let (machine, project, session, run) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_managed_owner(machine, project, session, run)
            .await?;
        let work = tempfile::tempdir()?;
        let runtime_root = work.path().join("managed");
        let manager = manager(db, machine, &runtime_root)?;
        let expires_at = expiry(30);

        let credential = issued(
            manager.issue(agent_run(run, session, expires_at)).await,
            "test_managed_credentials.py:82-92",
        );
        let role = format!("gobby_agent_{}_1", run.simple());
        assert_eq!(credential.role_name, role, "agent-run role name");
        assert_eq!(credential.credential_generation, 1, "first generation");
        assert_eq!(credential.managed_execution_id, run);
        assert_eq!(credential.expires_at, expires_at, "normalized expiry");
        assert_eq!(
            credential.bootstrap_path,
            execution_root(&runtime_root, run).join("bootstrap.json"),
            "bootstrap path"
        );
        assert_eq!(mode(&credential.bootstrap_path)?, 0o600, "bootstrap mode");
        assert_eq!(
            mode(&execution_root(&runtime_root, run))?,
            0o700,
            "execution dir mode"
        );
        assert_eq!(mode(&runtime_root)?, 0o700, "runtime root mode");

        let bootstrap = bootstrap_document(&credential.bootstrap_path)?;
        let keys: Vec<&str> = bootstrap
            .as_object()
            .map(|members| members.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            [
                "credential_generation",
                "database_url",
                "expires_at",
                "managed_execution_id",
                "role_name"
            ],
            "bootstrap fields"
        );
        assert_eq!(bootstrap["credential_generation"], 1);
        assert_eq!(bootstrap["role_name"], role.as_str());
        assert_eq!(bootstrap["managed_execution_id"], run.to_string());
        assert_eq!(
            bootstrap["expires_at"].as_str().and_then(parse_iso_utc),
            Some(expires_at),
            "bootstrap expiry is the expiry's isoformat()"
        );
        let dsn = bootstrap["database_url"].as_str().unwrap_or_default();
        let parsed: tokio_postgres::Config = dsn.parse()?;
        assert_eq!(parsed.get_user(), Some(role.as_str()), "scoped DSN user");
        assert!(
            parsed
                .get_password()
                .is_some_and(|password| !password.is_empty()),
            "the scoped DSN carries the role password"
        );
        assert_eq!(
            parsed.get_application_name(),
            Some(format!("gobby-agent-{run}").as_str()),
            "scoped DSN application_name"
        );
        let (agent, driver) = connect_as(dsn).await?;
        let current: String = agent
            .query_one("SELECT current_user::text", &[])
            .await?
            .get(0);
        assert_eq!(current, role, "the scoped role logs in");
        drop(agent);
        let _ = driver.await;

        assert_eq!(
            bindings(db, run).await?,
            [Binding {
                role_name: role.clone(),
                owner_kind: "agent_run".into(),
                agent_run_id: Some(run),
                session_id: Some(session),
                project_id: project,
                code_overlay_project_id: None,
                issuing_machine_id: machine,
                expires_at,
                credential_generation: 1,
                revoked: false,
                revocation_requested: false,
            }],
            "the agent-run binding issue_principal writes"
        );
        assert_eq!(
            audit(db, run).await?,
            [("issue".to_owned(), role.clone(), 1)],
            "one issue audit event"
        );
        assert_eq!(login_capable(db, &role).await?, Some(true), "LOGIN role");
        assert_eq!(
            manager.live_binding_generation(run).await.ok().flatten(),
            Some(1),
            "the live generation is the one current binding"
        );

        // Maintenance: gobby_mnt_<hex>_1, owner maintenance, the session column holding the
        // execution (baseline.sql:420-424), and the grant DSN naming the role.
        let maintenance = Uuid::new_v4();
        let issued_maintenance = manager
            .issue_maintenance(MaintenanceRequest {
                managed_execution_id: maintenance,
                project_id: project,
                expires_at,
                code_overlay_project_id: None,
            })
            .await;
        let maintenance_credential = match issued_maintenance {
            Ok(credential) => credential,
            Err(error) => panic!(
                "issue_maintenance must mint the maintenance principal \
                 (test_managed_credentials.py:156-165): {error:?}"
            ),
        };
        let mnt_role = format!("gobby_mnt_{}_1", maintenance.simple());
        assert_eq!(maintenance_credential.credential.role_name, mnt_role);
        assert_eq!(maintenance_credential.credential.credential_generation, 1);
        let parsed: tokio_postgres::Config = maintenance_credential.dsn().parse()?;
        assert_eq!(
            parsed.get_user(),
            Some(mnt_role.as_str()),
            "maintenance DSN user"
        );
        assert!(
            maintenance_credential.credential.bootstrap_path.is_file(),
            "maintenance bootstrap"
        );
        assert_eq!(
            bindings(db, maintenance).await?,
            [Binding {
                role_name: mnt_role.clone(),
                owner_kind: "maintenance".into(),
                agent_run_id: None,
                session_id: Some(maintenance),
                project_id: project,
                code_overlay_project_id: None,
                issuing_machine_id: machine,
                expires_at,
                credential_generation: 1,
                revoked: false,
                revocation_requested: false,
            }],
            "the maintenance binding issue_maintenance_principal writes"
        );
        let (agent, driver) = connect_as(maintenance_credential.dsn()).await?;
        let current: String = agent
            .query_one("SELECT current_user::text", &[])
            .await?
            .get(0);
        assert_eq!(current, mnt_role, "the maintenance role logs in");
        drop(agent);
        let _ = driver.await;
        Ok(())
    })
    .await
}

/// Python's revocation paths: a forced revocation before any binding blocks issue until
/// released (test_managed_credential_recovery.py:678-698); a forced revocation refuses a
/// generation (:640-650); `revoke` cuts the live session, drops the role and removes the
/// bootstrap, and repeats as a completed no-op (test_managed_credentials.py:110-146); a forced
/// revocation of a live binding leaves no unrevoked binding, and issue stays refused
/// (test_managed_credential_recovery.py:311-341, :624-634).
#[tokio::test]
async fn revoke_and_force_revoke() -> Result<()> {
    database_case(async |db| {
        let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
        let (session, run) = (Uuid::new_v4(), Uuid::new_v4());
        let (forced_session, forced_run) = (Uuid::new_v4(), Uuid::new_v4());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_managed_owner(machine, project, session, run)
            .await?;
        db.seed_managed_owner(machine, project, forced_session, forced_run)
            .await?;
        let work = tempfile::tempdir()?;
        let runtime_root = work.path().join("managed");
        let manager = manager(db, machine, &runtime_root)?;

        // Forced before the first binding: completed, and issue is refused with no binding.
        let outcome = manager.force_revoke(run).await;
        assert!(
            outcome
                .as_ref()
                .is_ok_and(|outcome| outcome.completed && outcome.revoked_count == 0),
            "force_revoke before any binding completes with nothing revoked \
             (test_managed_credential_recovery.py:684): {outcome:?}"
        );
        assert!(forced(db, run).await?, "the forced revocation is recorded");
        let refused = manager.issue(agent_run(run, session, expiry(30))).await;
        assert!(
            matches!(refused, Err(CredentialError::Authorization)),
            "a force-revoked execution refuses issue as CredentialAuthorizationError \
             (test_managed_credential_recovery.py:685-692): {:?}",
            refused.err()
        );
        assert!(
            bindings(db, run).await?.is_empty(),
            "no binding after the refusal"
        );

        // A forced revocation names no generation.
        let bound = manager.revoke(run, Some(1), "operator-forced").await;
        assert!(
            matches!(bound, Err(CredentialError::InvalidRequest(_))),
            "operator-forced with a generation is a ValueError \
             (test_managed_credential_recovery.py:646-647): {bound:?}"
        );

        // Released, the execution issues again.
        assert_eq!(
            manager.release_forced_revocation(run).await.ok(),
            Some(true),
            "release deletes the forced revocation"
        );
        assert_eq!(
            manager.release_forced_revocation(run).await.ok(),
            Some(false),
            "a second release finds nothing"
        );
        let credential = issued(
            manager.issue(agent_run(run, session, expiry(30))).await,
            "test_managed_credentials.py:82-92",
        );
        let bootstrap = bootstrap_document(&credential.bootstrap_path)?;
        let dsn = bootstrap["database_url"].as_str().unwrap_or_default();
        let (agent, driver) = connect_as(dsn).await?;
        agent.simple_query("SELECT 1").await?;

        // revoke: completed, one role revoked, its session cut, role and bootstrap gone.
        let outcome = manager.revoke(run, None, "test-terminal").await;
        assert!(
            outcome.as_ref().is_ok_and(|outcome| outcome.completed
                && outcome.revoked_count == 1
                && !outcome.retry_recorded
                && outcome.failure_code.is_none()),
            "revoke completes with one role (test_managed_credentials.py:110-119): {outcome:?}"
        );
        assert!(
            agent.simple_query("SELECT 1").await.is_err(),
            "revoke terminates the role's session"
        );
        drop(agent);
        let _ = driver.await;
        assert!(
            !credential.bootstrap_path.exists(),
            "revoke removes the bootstrap"
        );
        assert!(
            !execution_root(&runtime_root, run)
                .join("revocation-retry.json")
                .exists(),
            "a completed revoke leaves no retry record"
        );
        assert_eq!(
            login_capable(db, &credential.role_name).await?,
            None,
            "role dropped"
        );
        let rows = bindings(db, run).await?;
        assert!(
            rows.len() == 1 && rows[0].revoked && rows[0].revocation_requested,
            "the binding is revoked: {rows:?}"
        );
        // revoke_principal (baseline.sql:1228-1330) counts the role's sessions in
        // pg_stat_activity, which is snapshotted per transaction, so the first call still sees
        // the backend it just terminated: it writes revoke_retry and returns -1. Python's poll
        // (managed_credentials.py:307-321) calls again and that call writes revoke.
        assert_eq!(
            audit(db, run).await?,
            [
                ("issue".to_owned(), credential.role_name.clone(), 1),
                ("revoke_retry".to_owned(), credential.role_name.clone(), 1),
                ("revoke".to_owned(), credential.role_name.clone(), 1),
            ],
            "issue, the live-session retry, then revoke audit events"
        );
        assert_eq!(
            manager.live_binding_generation(run).await.ok(),
            Some(None),
            "no live generation after revoke"
        );
        let repeated = manager.revoke(run, None, "test-repeat").await;
        assert!(
            repeated
                .as_ref()
                .is_ok_and(|outcome| outcome.completed && outcome.revoked_count == 0),
            "a repeated revoke completes with nothing revoked \
             (test_managed_credentials.py:121-123): {repeated:?}"
        );

        // Forced revocation of a live binding.
        let live = issued(
            manager
                .issue(agent_run(forced_run, forced_session, expiry(30)))
                .await,
            "test_managed_credentials.py:82-92",
        );
        let outcome = manager.force_revoke(forced_run).await;
        assert!(
            outcome
                .as_ref()
                .is_ok_and(|outcome| outcome.completed && outcome.revoked_count == 1),
            "force_revoke completes and revokes the live role \
             (test_managed_credential_recovery.py:322): {outcome:?}"
        );
        assert!(
            forced(db, forced_run).await?,
            "the forced revocation is recorded"
        );
        let rows = bindings(db, forced_run).await?;
        assert!(
            rows.len() == 1 && rows.iter().all(|binding| binding.revoked),
            "no unrevoked binding remains (test_managed_credential_recovery.py:336-341): {rows:?}"
        );
        assert!(
            !live.bootstrap_path.exists(),
            "force_revoke removes the bootstrap"
        );
        assert_eq!(
            login_capable(db, &live.role_name).await?,
            None,
            "forced role dropped"
        );
        let refused = manager
            .issue(agent_run(forced_run, forced_session, expiry(30)))
            .await;
        assert!(
            matches!(refused, Err(CredentialError::Authorization)),
            "issue stays refused while forced: {:?}",
            refused.err()
        );
        assert_eq!(
            bindings(db, forced_run).await?.len(),
            1,
            "the refusal mints no successor generation"
        );
        Ok(())
    })
    .await
}
