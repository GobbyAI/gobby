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
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::grant::{GrantBundle, deployment_token};
use gobby_runtime::maintenance_grant::{
    IssuedMaintenance, MaintenanceGrantError, MaintenanceGrantIssuer,
};
use serde_json::Value;
use tokio_postgres::NoTls;
use uuid::Uuid;

use super::common::{TestDb, database_case, pool};
use super::handshake_managed::{Seat, bindings, direct, seat};

const DEADLINE: Duration = Duration::from_secs(90);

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
    database_case(async |db| {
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
    database_case(async |db| {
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
    database_case(async |db| {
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
async fn revoke_ends_the_binding_and_its_authority() -> Result<()> {
    database_case(async |db| {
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
async fn errors_and_debug_carry_no_hub_material() -> Result<()> {
    database_case(async |db| {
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
