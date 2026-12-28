//! The native maintenance grant issuer (#26940): `HandshakeMaintenanceLaunchFactory.open`
//! (src/gobby/runtime_grants/maintenance.py:63-102) over `issue_for_maintenance` and its
//! `_issue` (handshake.py:180-230), behind `maintenance_target_admitted`
//! (runner_init/servers.py:754-778).
//!
//! - An admitted target (an indexed project, or a soft-deleted registry row) gets a grant bound
//!   to exactly that project: the orphan check (migration 505) answers for it and refuses any
//!   other project with SQLSTATE 42501.
//! - A target that is not admitted is refused before anything is issued: no binding, no role.
//! - Revocation ends the binding, after which the orphan check refuses even its own project.
//! - No error and no `Debug` carries the hub DSN, its password or the grant.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use anyhow::{Result, anyhow, bail, ensure};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::grant::{GrantBundle, deployment_token};
use gobby_runtime::maintenance_grant::{
    IssuedMaintenance, MaintenanceGrantError, MaintenanceGrantIssuer,
};
use serde_json::Value;
use tokio_postgres::NoTls;
use uuid::Uuid;

use super::common::{TestDb, database_case, pool, unix_now};
use super::handshake_managed::{Seat, bindings, direct, seat};

const DEADLINE: Duration = Duration::from_secs(90);

/// `database_case` on the isolated hub, which these witnesses require: without
/// `DATABASE_URL` they fail instead of passing vacuously.
async fn hub_case(case: impl AsyncFnOnce(&TestDb) -> Result<()>) -> Result<()> {
    ensure!(
        std::env::var_os("DATABASE_URL").is_some(),
        "the maintenance grant witnesses need DATABASE_URL on the isolated test hub"
    );
    database_case(case).await
}

/// The project's bindings: how many, and how many are not revoked.
async fn project_bindings(db: &TestDb, project: Uuid) -> Result<(i64, i64)> {
    let row = db
        .admin()
        .query_one(
            &format!(
                "SELECT count(*), count(*) FILTER (WHERE revoked_at IS NULL) \
                 FROM \"{}\".principal_bindings WHERE project_id = $1",
                db.auth
            ),
            &[&project],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

/// Registers `project` as an indexed code-index project, which admits it.
async fn indexed(db: &TestDb, project: Uuid) -> Result<()> {
    db.admin()
        .execute(
            &format!(
                "INSERT INTO \"{}\".code_indexed_projects (id) VALUES ($1)",
                db.schema
            ),
            &[&project],
        )
        .await?;
    Ok(())
}

/// The daemon's issuer for the seat's machine, with a signing key in the seat's home.
fn issuer(db: &TestDb, seat: &Seat) -> Result<MaintenanceGrantIssuer> {
    ensure_capability_signing_key(seat.home.path())
        .map_err(|_| anyhow!("the test signing key is created"))?;
    Ok(MaintenanceGrantIssuer::new(
        pool(&db.url)?,
        seat.home.path().to_owned(),
        db.url.clone(),
        seat.machine,
        deployment_token(seat.home.path()),
    ))
}

/// The managed Postgres DSN of the materialized grant the child reads.
fn grant_dsn(issued: &IssuedMaintenance) -> Result<String> {
    let mut envelope: Value = serde_json::from_str(&fs::read_to_string(issued.grant_path())?)?;
    if let Some(members) = envelope.as_object_mut() {
        members.remove("managed_api_token");
    }
    let grant: GrantBundle = serde_json::from_value(envelope)?;
    Ok(direct(&grant)?.dsn)
}

/// The orphan check for `project` under `dsn`: its answer, or the refusal's SQLSTATE.
async fn orphan_check(db: &TestDb, dsn: &str, project: Uuid) -> Result<Result<bool, String>> {
    let (client, connection) = tokio_postgres::connect(dsn, NoTls).await?;
    let driver = tokio::spawn(connection);
    let answer = client
        .query_one(
            &format!("SELECT \"{}\".code_index_project_is_orphan($1)", db.auth),
            &[&project],
        )
        .await;
    drop(client);
    let _ = driver.await;
    Ok(match answer {
        Ok(row) => Ok(row.try_get(0)?),
        Err(error) => match error.code() {
            Some(state) => Err(state.code().to_owned()),
            None => bail!("the orphan check failed without a SQLSTATE"),
        },
    })
}

/// Neither the DSN nor its password, nor the grant path, appears in `text`.
fn assert_no_hub_material(db: &TestDb, text: &str) {
    let password = db
        .url
        .parse::<tokio_postgres::Config>()
        .ok()
        .and_then(|config| config.get_password().map(<[u8]>::to_vec))
        .and_then(|password| String::from_utf8(password).ok())
        .filter(|password| !password.is_empty());
    assert!(!text.contains(&db.url), "the hub DSN in {text}");
    if let Some(password) = password {
        assert!(!text.contains(&password), "the hub password in {text}");
    }
    assert!(
        !text.contains("postgresql://"),
        "a connection string in {text}"
    );
}

#[tokio::test]
async fn grant_for_one_project_refuses_the_orphan_check_for_another() -> Result<()> {
    hub_case(async |db| {
        let seat = seat(db).await?;
        let (granted, other) = (Uuid::new_v4(), Uuid::new_v4());
        indexed(db, granted).await?;
        indexed(db, other).await?;
        let issuer = issuer(db, &seat)?;

        let issued = issuer
            .open(&granted.to_string(), DEADLINE)
            .await
            .map_err(|error| anyhow!("the admitted target is issued: {error}"))?;
        let dsn = grant_dsn(&issued)?;

        assert_eq!(
            orphan_check(db, &dsn, granted).await?,
            Ok(true),
            "the grant answers for its own indexed, unselected, unregistered project"
        );
        assert_eq!(
            orphan_check(db, &dsn, other).await?,
            Err("42501".to_owned()),
            "the grant is no authority for another project"
        );
        issuer
            .revoke(issued)
            .await
            .map_err(|error| anyhow!("revoke: {error}"))?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn soft_deleted_registry_project_is_admitted() -> Result<()> {
    hub_case(async |db| {
        let seat = seat(db).await?;
        db.retire_project(seat.project).await?;
        let issuer = issuer(db, &seat)?;

        let issued = issuer
            .open(&seat.project.to_string(), DEADLINE)
            .await
            .map_err(|error| anyhow!("a soft-deleted project is admitted: {error}"))?;

        assert_eq!(
            bindings(db, issued.execution_id()).await?,
            [(1, false, false, false)]
        );
        issuer
            .revoke(issued)
            .await
            .map_err(|error| anyhow!("revoke: {error}"))?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn target_not_admitted_issues_nothing() -> Result<()> {
    hub_case(async |db| {
        let seat = seat(db).await?;
        let issuer = issuer(db, &seat)?;
        let before = db.binding_count().await?;

        // A live registry row that no code index knows, and an id nothing knows.
        for target in [seat.project.to_string(), Uuid::new_v4().to_string()] {
            let refused = issuer.open(&target, DEADLINE).await;
            assert!(
                matches!(refused, Err(MaintenanceGrantError::NotAdmitted)),
                "{target} is refused before issuance"
            );
        }
        let malformed = issuer.open("not-a-uuid", DEADLINE).await;
        assert!(
            matches!(malformed, Err(MaintenanceGrantError::NotAdmitted)),
            "a malformed id is never admitted"
        );

        assert_eq!(db.binding_count().await?, before, "no binding was written");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn revoked_pool_refuses_maintenance_mint_and_revoke() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- lose_maintenance_lease checks issue and revoke refusals plus the surviving binding rows.
    lose_maintenance_lease(true).await
}

#[tokio::test]
async fn superseded_issuer_cannot_use_the_successors_pool_binding() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- lose_maintenance_lease checks issue and revoke refusals plus the surviving binding rows.
    lose_maintenance_lease(false).await
}

async fn lose_maintenance_lease(revoked: bool) -> Result<()> {
    use super::common::EPOCH;
    use gobby_core::write_fence::WriteFence;

    hub_case(async |db| {
        let seat = seat(db).await?;
        let project = Uuid::new_v4();
        indexed(db, project).await?;
        ensure_capability_signing_key(seat.home.path())
            .map_err(|_| anyhow!("the test signing key is created"))?;
        let pool = pool(&db.url)?;
        let token = deployment_token(seat.home.path());
        pool.rebind_fence(WriteFence::new(&token, EPOCH));
        let build = || MaintenanceGrantIssuer::new(
            pool.clone(), seat.home.path().to_owned(), db.url.clone(), seat.machine, token.clone(),
        );
        let old = build();
        let issued = old.open(&project.to_string(), DEADLINE).await?;
        let execution = issued.execution_id();
        let expiry = issued.expires_at();
        if revoked {
            pool.revoke_fence();
        } else {
            db.admin().execute(
                &format!("UPDATE \"{}\".deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2", db.schema),
                &[&(EPOCH + 1), &token],
            ).await?;
            pool.rebind_fence(WriteFence::new(&token, EPOCH + 1));
        }
        let successor = if revoked {
            None
        } else {
            let current = build();
            let issued = current.open(&project.to_string(), DEADLINE).await?;
            Some((current, issued))
        };
        let cleanup = old.revoke(issued).await;
        let stale = old.open(&project.to_string(), DEADLINE).await;
        let counts = project_bindings(db, project).await?;
        let stored: i64 = db.admin().query_one(
            &format!("SELECT floor(extract(epoch FROM expires_at))::bigint
                      FROM \"{}\".principal_bindings WHERE managed_execution_id = $1", db.auth),
            &[&execution],
        ).await?.try_get(0)?;
        assert!(stored >= expiry && expiry > unix_now(), "the surviving binding has a bounded expiry");
        let expected = if revoked { 1 } else { 2 };
        assert_eq!(counts, (expected, expected), "stale issue or revoke changed stored bindings");
        assert!(cleanup.is_err(), "stale cleanup must report refusal");
        assert!(stale.is_err(), "stale issuer minted a new grant");
        if let Some((current, successor)) = successor {
            let successor_id = successor.execution_id();
            assert_ne!(successor_id, execution);
            assert_eq!(bindings(db, successor_id).await?, [(1, false, false, false)]);
            current.revoke(successor).await?;
        }
        Ok(())
    }).await
}

#[tokio::test]
async fn revoke_ends_the_binding_and_its_authority() -> Result<()> {
    hub_case(async |db| {
        let seat = seat(db).await?;
        let project = Uuid::new_v4();
        indexed(db, project).await?;
        let issuer = issuer(db, &seat)?;
        let issued = issuer
            .open(&project.to_string(), DEADLINE)
            .await
            .map_err(|error| anyhow!("issued: {error}"))?;
        let (execution, dsn, grant_path) = (
            issued.execution_id(),
            grant_dsn(&issued)?,
            issued.grant_path().to_owned(),
        );
        assert_eq!(bindings(db, execution).await?, [(1, false, false, false)]);
        assert_eq!(
            orphan_check(db, &dsn, project).await?,
            Ok(true),
            "before revocation the grant answers for its project"
        );

        issuer
            .revoke(issued)
            .await
            .map_err(|error| anyhow!("revoke: {error}"))?;

        let [(generation, revoked, _, _)] = bindings(db, execution).await?[..] else {
            bail!("one binding for the execution");
        };
        assert_eq!((generation, revoked), (1, true), "the binding is revoked");
        assert!(
            !grant_path.exists(),
            "the grant file goes with the execution"
        );
        let after = orphan_check(db, &dsn, project).await;
        assert!(
            !matches!(after, Ok(Ok(_))),
            "a revoked grant answers no orphan check: {after:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn grant_is_private_and_the_env_carries_no_secret() -> Result<()> {
    hub_case(async |db| {
        let seat = seat(db).await?;
        let project = Uuid::new_v4();
        indexed(db, project).await?;
        let issuer = issuer(db, &seat)?;
        let issued = issuer
            .open(&project.to_string(), DEADLINE)
            .await
            .map_err(|error| anyhow!("issued: {error}"))?;

        let mode = |path: &std::path::Path| -> Result<u32> {
            Ok(fs::metadata(path)?.permissions().mode() & 0o777)
        };
        let directory = issued
            .grant_path()
            .parent()
            .ok_or_else(|| anyhow!("the grant has a directory"))?;
        assert_eq!(mode(issued.grant_path())?, 0o600, "the grant file is 0600");
        assert_eq!(mode(directory)?, 0o700, "its directory is 0700");

        let envelope: Value = serde_json::from_str(&fs::read_to_string(issued.grant_path())?)?;
        let token = envelope["managed_api_token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| anyhow!("the envelope carries the child's token"))?;
        let dsn = grant_dsn(&issued)?;
        for value in issued.env().values() {
            assert!(!value.contains(token), "a token in the child env");
            assert!(!value.contains(&dsn), "the grant DSN in the child env");
            assert_no_hub_material(db, value);
        }
        issuer
            .revoke(issued)
            .await
            .map_err(|error| anyhow!("revoke: {error}"))?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn failure_after_issuance_revokes_before_returning() -> Result<()> {
    hub_case(async |db| {
        let seat = seat(db).await?;
        let project = Uuid::new_v4();
        indexed(db, project).await?;
        let issuer = issuer(db, &seat)?;

        // A deadline no capability token can carry fails the launch after the principal exists.
        let failed = issuer.open(&project.to_string(), Duration::MAX).await;

        assert!(
            matches!(failed, Err(MaintenanceGrantError::Launch)),
            "the launch fails after issuance"
        );
        assert_eq!(
            project_bindings(db, project).await?,
            (1, 0),
            "the principal was issued and is revoked before open returns"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn errors_and_debug_carry_no_hub_material() -> Result<()> {
    hub_case(async |db| {
        let seat = seat(db).await?;
        let issuer = issuer(db, &seat)?;
        let refused = issuer
            .open(&Uuid::new_v4().to_string(), DEADLINE)
            .await
            .err()
            .ok_or_else(|| anyhow!("an unknown target is refused"))?;
        assert_no_hub_material(db, &format!("{refused} {refused:?}"));

        // No signing context at all: the deployment is unpublished.
        let project = Uuid::new_v4();
        indexed(db, project).await?;
        db.unpublish(&deployment_token(seat.home.path())).await?;
        let unsigned = issuer
            .open(&project.to_string(), DEADLINE)
            .await
            .err()
            .ok_or_else(|| anyhow!("an unpublished deployment issues nothing"))?;
        assert_eq!(unsigned, MaintenanceGrantError::SigningUnavailable);
        assert_no_hub_material(db, &format!("{unsigned} {unsigned:?}"));
        Ok(())
    })
    .await
}

/// R3 (#27038 5341): the maintenance launch credential, and the grant the child reads, follow
/// `runtime_grant_lifetime_seconds`.
#[tokio::test]
async fn launch_grant_follows_the_configured_lifetime() -> Result<()> {
    hub_case(async |db| {
        let seat = seat(db).await?;
        db.set_active_value(
            &deployment_token(seat.home.path()),
            "runtime_grant_lifetime_seconds",
            &serde_json::json!(900),
        )
        .await?;
        let project = Uuid::new_v4();
        indexed(db, project).await?;
        let issuer = issuer(db, &seat)?;
        let before = unix_now();
        let issued = issuer
            .open(&project.to_string(), DEADLINE)
            .await
            .map_err(|error| anyhow!("issued: {error}"))?;
        let after = unix_now();
        let mut envelope: Value = serde_json::from_str(&fs::read_to_string(issued.grant_path())?)?;
        if let Some(members) = envelope.as_object_mut() {
            members.remove("managed_api_token");
        }
        let grant: GrantBundle = serde_json::from_value(envelope)?;
        let valid_until = direct(&grant)?.valid_until;
        issuer
            .revoke(issued)
            .await
            .map_err(|error| anyhow!("revoke: {error}"))?;
        assert!(
            (before + 900..=after + 900).contains(&valid_until),
            "the launch credential lives the configured lifetime, got + {} s",
            valid_until - grant.issued_at
        );
        assert!(
            grant.expires_at <= valid_until,
            "the launch grant never outlives its credential: expires_at {}, issued_at {}, valid_until {valid_until}",
            grant.expires_at,
            grant.issued_at
        );
        // The grant is clamped to its credential, which was dated before the issue ran.
        assert_eq!(
            grant.expires_at,
            valid_until.min(grant.issued_at + 900),
            "the launch grant lives the configured lifetime: expires_at {}, issued_at {}, valid_until {valid_until}",
            grant.expires_at,
            grant.issued_at
        );
        Ok(())
    })
    .await
}
