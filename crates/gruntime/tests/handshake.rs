//! Native `POST /api/runtime/handshake`: an API-key caller's handshake issues a signed
//! interactive grant, reuses the principal it already issued, and rejects with the
//! Python codes. Each case runs against an isolated schema rendered from the baseline.

use super::common::{
    CONFIG_REVISION, EPOCH, HANDSHAKE_PATH, SECRET, TestDb, call, claims, daemon_home,
    database_case, family, handshake_request, json_body, pool, unix_now, vector_case,
};
use anyhow::{Result, anyhow, bail, ensure};
use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, COOKIE};
use axum::http::{Method, Request, Response, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gobby_core::grant::presentation::{PresentationContext, verify_static};
use gobby_core::grant::{
    EXPECTED_API_CONTRACT, GRANT_VERSION, GrantBundle, GrantCapabilities, PostgresCapability,
    PrincipalKind, deployment_token, expected_schema_identity,
};
use gobby_runtime::secrets::SecretStore;
use serde_json::{Value, json};
use uuid::Uuid;

fn body(machine: Uuid, project: Uuid, session: Option<Uuid>) -> Value {
    json!({
        "machine_id": machine.to_string(),
        "project_id": project.to_string(),
        "session_id": session.map(|id| id.to_string()),
    })
}

async fn issue(
    family: &gobby_runtime::RuntimeFamily,
    machine: Uuid,
    project: Uuid,
) -> Result<GrantBundle> {
    let response = call(
        family,
        handshake_request(&machine.to_string(), &body(machine, project, None)),
    )
    .await;
    ensure!(
        response.status() == StatusCode::OK,
        "handshake status {}",
        response.status()
    );
    let issued = json_body(response).await;
    Ok(serde_json::from_value(issued["grant"].clone())?)
}

/// The interactive DSN, role, and generation the grant carries.
fn interactive(grant: &GrantBundle) -> Result<(String, String, i64)> {
    let PostgresCapability::Direct {
        dsn,
        role_name,
        credential_generation,
        ..
    } = &grant.capabilities.postgres
    else {
        bail!("interactive grants issue PostgresDirect");
    };
    Ok((dsn.clone(), role_name.clone(), *credential_generation))
}

fn password(dsn: &str) -> Result<String> {
    let config: tokio_postgres::Config = dsn.parse()?;
    Ok(String::from_utf8(
        config.get_password().unwrap_or_default().to_vec(),
    )?)
}

async fn rejected(response: Response<Body>) -> (StatusCode, Value) {
    (response.status(), json_body(response).await)
}

#[tokio::test]
async fn interactive_handshake_issues_signed_grant() -> Result<()> {
    database_case(async |db| {
        let (machine, project, session) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let home = daemon_home(machine, &db.url)?;
        let token = deployment_token(home.path());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_deployment(&token).await?;
        db.publish(&token, &vector_case("loopback_direct")?["values"])
            .await?;
        let family = family(&db.url, home.path())?;

        let before = unix_now();
        let response = call(
            &family,
            handshake_request(&machine.to_string(), &body(machine, project, Some(session))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        let issued = json_body(response).await;
        assert_eq!(issued["deployment_token"], token);
        assert_eq!(issued["fencing_epoch"], EPOCH);

        let grant: GrantBundle = serde_json::from_value(issued["grant"].clone())?;
        let context = PresentationContext {
            token: &token,
            fencing_epoch: EPOCH,
            signing_secret: SECRET.as_bytes(),
        };
        verify_static(&grant, &context, unix_now())
            .map_err(|rejection| anyhow!("{rejection:?}"))?;
        assert_eq!(grant.version, GRANT_VERSION);
        assert_eq!(grant.api_contract, EXPECTED_API_CONTRACT);
        assert_eq!(grant.config_revision, CONFIG_REVISION);
        assert_eq!(grant.deployment.token, token);
        assert_eq!(grant.deployment.fencing_epoch, EPOCH);
        assert_eq!(grant.schema_identity, expected_schema_identity());
        assert_eq!(grant.principal.kind, PrincipalKind::Interactive);
        assert_eq!(grant.principal.machine_id, machine.to_string());
        assert_eq!(grant.principal.project_id, project.to_string());
        assert_eq!(grant.principal.execution_id, None);
        assert_eq!(grant.principal.session_id, Some(session.to_string()));
        assert_eq!(grant.principal.code_overlay_project_id, None);
        assert!((before..=unix_now()).contains(&grant.issued_at));

        let (dsn, role_name, generation) = interactive(&grant)?;
        let PostgresCapability::Direct { valid_until, .. } = grant.capabilities.postgres.clone()
        else {
            bail!("interactive grants issue PostgresDirect");
        };
        assert_eq!(grant.expires_at, (grant.issued_at + 3600).min(valid_until));
        let config: tokio_postgres::Config = dsn.parse()?;
        assert_eq!(config.get_user(), Some(role_name.as_str()));
        assert_eq!(config.get_dbname(), Some("gobby_test"));
        // Python's hub conninfo carries the UTC session timezone, and the issued DSN is
        // built from it, so the issued session must carry it too.
        assert_eq!(
            config.get_options(),
            Some(format!("-csearch_path={} -ctimezone=UTC", db.schema).as_str())
        );

        // The capabilities are Python's for the same published state, with the
        // issued Postgres grant substituted for the fixture's.
        let mut expected: GrantCapabilities =
            serde_json::from_value(vector_case("loopback_direct")?["expected"].clone())?;
        expected.postgres = grant.capabilities.postgres.clone();
        assert_eq!(grant.capabilities, expected);
        assert_eq!(generation, 1);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn reused_principal_returns_the_sealed_password() -> Result<()> {
    database_case(async |db| {
        let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
        let home = daemon_home(machine, &db.url)?;
        let token = deployment_token(home.path());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_deployment(&token).await?;
        db.publish(&token, &vector_case("loopback_direct")?["values"])
            .await?;
        let family = family(&db.url, home.path())?;

        let fresh = issue(&family, machine, project).await?;
        let reused = issue(&family, machine, project).await?;
        let (fresh_dsn, fresh_role, fresh_generation) = interactive(&fresh)?;
        let (reused_dsn, reused_role, reused_generation) = interactive(&reused)?;
        assert_eq!(reused_role, fresh_role);
        assert_eq!(reused_generation, fresh_generation);
        let sealed = password(&fresh_dsn)?;
        assert_eq!(password(&reused_dsn)?, sealed);

        // The fresh issuance stored material that the daemon's own secret store opens.
        let (ciphertext, aad) = db
            .stored_material(&token, machine, project, fresh_generation)
            .await?;
        assert_eq!(
            aad,
            format!("{token}:{machine}:{project}:{fresh_generation}")
        );
        let store = SecretStore::new(pool(&db.url)?, home.path().to_owned());
        let opened = store.open_sealed(&ciphertext, aad.as_bytes()).await?;
        assert_eq!(String::from_utf8(opened)?, sealed);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn handshake_rejections_match_python_codes() -> Result<()> {
    database_case(async |db| {
        let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
        let home = daemon_home(machine, &db.url)?;
        let token = deployment_token(home.path());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_deployment(&token).await?;
        db.publish(&token, &vector_case("loopback_direct")?["values"]).await?;
        let family = family(&db.url, home.path())?;

        let forwarded = Uuid::new_v4();
        let mismatched = handshake_request(&forwarded.to_string(), &body(machine, project, None));
        let (status, rejection) = rejected(call(&family, mismatched).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            rejection,
            json!({
                "code": "claims_mismatch",
                "error": "claims_mismatch",
                "message": "operator machine_id must match the authenticated machine",
            })
        );

        let invalid = handshake_request(
            &machine.to_string(),
            &json!({"machine_id": machine.to_string(), "project_id": project.to_string(), "extra": 1}),
        );
        let (status, rejection) = rejected(call(&family, invalid).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(rejection, json!({"detail": "invalid handshake request"}));

        let unseeded = Uuid::new_v4();
        let (status, rejection) = rejected(
            call(&family, claim_for(machine, unseeded)).await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(rejection["code"], "claims_mismatch");
        assert_eq!(rejection["message"], "project is not admitted");

        let retired = Uuid::new_v4();
        db.seed_project(retired).await?;
        db.retire_project(retired).await?;
        let (_, rejection) = rejected(call(&family, claim_for(machine, retired)).await).await;
        assert_eq!(rejection["message"], "project is not admitted");

        for (overlay, message) in [
            (project.to_string(), "code_overlay_project_id must differ from project_id"),
            ("not-a-uuid".to_owned(), "code_overlay_project_id must be a UUID"),
        ] {
            let mut overlay_body = body(machine, project, None);
            overlay_body["code_overlay_project_id"] = json!(overlay);
            let request = handshake_request(&machine.to_string(), &overlay_body);
            let (status, rejection) = rejected(call(&family, request).await).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(rejection["code"], "claims_mismatch");
            assert_eq!(rejection["message"], message);
        }

        // An unregistered overlay is refused by the issuer; its SQLSTATE maps to the claim.
        let mut unregistered = body(machine, project, None);
        unregistered["code_overlay_project_id"] = json!(Uuid::new_v4().to_string());
        let (status, rejection) = rejected(
            call(&family, handshake_request(&machine.to_string(), &unregistered)).await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(rejection["code"], "claims_mismatch");

        db.unpublish(&token).await?;
        let (status, rejection) = rejected(call(&family, claim_for(machine, project)).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(rejection, json!({"detail": "handshake service unavailable"}));
        db.publish(&token, &vector_case("loopback_direct")?["values"]).await?;

        // No signing context: Python's factory raises before any caller branch
        // (servers.py:690-695), so the interactive caller gets the app's catch-all 500 (R47.1).
        db.unseed_deployment(&token).await?;
        let (status, rejection) = rejected(call(&family, claim_for(machine, project)).await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            rejection,
            json!({"status": "error", "message": "Internal server error", "error_logged": true})
        );
        db.seed_deployment(&token).await?;

        db.drop_credential_writer().await?;
        let (status, rejection) = rejected(call(&family, claim_for(machine, project)).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            rejection,
            json!({
                "code": "credential_issuance_failed",
                "error": "credential_issuance_failed",
                "message": "credential issuance failed",
            })
        );
        Ok(())
    })
    .await
}

/// Python's `issue_interactive` commits its daemon heartbeat before the issuance transaction,
/// so an issuance the issuer refuses still leaves the heartbeat committed.
#[tokio::test]
async fn a_refused_issuance_keeps_its_daemon_heartbeat() -> Result<()> {
    database_case(async |db| {
        let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
        let home = daemon_home(machine, &db.url)?;
        let token = deployment_token(home.path());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_deployment(&token).await?;
        db.publish(&token, &vector_case("loopback_direct")?["values"])
            .await?;
        let family = family(&db.url, home.path())?;

        let mut unregistered = body(machine, project, None);
        unregistered["code_overlay_project_id"] = json!(Uuid::new_v4().to_string());
        let (status, _) = rejected(
            call(
                &family,
                handshake_request(&machine.to_string(), &unregistered),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            db.daemon_registered(machine).await?,
            "the refused issuance rolled back its daemon heartbeat"
        );
        Ok(())
    })
    .await
}

fn claim_for(machine: Uuid, project: Uuid) -> Request<Body> {
    handshake_request(&machine.to_string(), &body(machine, project, None))
}

#[tokio::test]
async fn callerless_handshakes_are_not_claimed() -> Result<()> {
    let home = tempfile::tempdir()?;
    let family = family(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        home.path(),
    )?;
    let identified = handshake_request(
        &Uuid::new_v4().to_string(),
        &body(Uuid::new_v4(), Uuid::new_v4(), None),
    );
    assert!(claims(&family, &identified.into_parts().0));

    let cookie_only = Request::builder()
        .method(Method::POST)
        .uri(HANDSHAKE_PATH)
        .header(COOKIE, "gobby_session=abc")
        .body(Body::empty())?;
    assert!(!claims(&family, &cookie_only.into_parts().0));

    let unauthenticated = Request::builder()
        .method(Method::POST)
        .uri(HANDSHAKE_PATH)
        .body(Body::empty())?;
    assert!(!claims(&family, &unauthenticated.into_parts().0));
    Ok(())
}

/// A sealed binding opens only under the identity it was sealed for: its config key,
/// its fingerprint and the deployment token. Any other identity fails closed, and the
/// response never carries the plaintext.
#[tokio::test]
async fn sealed_config_binding_opens_only_for_its_identity() -> Result<()> {
    database_case(async |db| {
        let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
        let home = daemon_home(machine, &db.url)?;
        let token = deployment_token(home.path());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_deployment(&token).await?;
        let store = SecretStore::new(pool(&db.url)?, home.path().to_owned());
        let values = vector_case("falkor_secret_binding_direct")?["values"].clone();
        let key = "databases.falkordb.password";
        let sealed = seal_binding(&store, &token, key, "fp-1").await?;
        db.publish_with_bindings(&token, &values, &binding(key, "fp-1", &sealed))
            .await?;
        let family = family(&db.url, home.path())?;

        let grant = issue(&family, machine, project).await?;
        let mut expected: GrantCapabilities = serde_json::from_value(
            vector_case("falkor_secret_binding_direct")?["expected"].clone(),
        )?;
        expected.postgres = grant.capabilities.postgres.clone();
        assert_eq!(grant.capabilities, expected);

        let other_key = "databases.qdrant.api_key";
        let tampered = [
            ("fingerprint", binding(key, "fp-2", &sealed)),
            (
                "config key",
                binding(
                    key,
                    "fp-1",
                    &seal_binding(&store, &token, other_key, "fp-1").await?,
                ),
            ),
            (
                "deployment token",
                binding(
                    key,
                    "fp-1",
                    &seal_binding(&store, "other-deployment-token", key, "fp-1").await?,
                ),
            ),
            (
                "ciphertext",
                binding(key, "fp-1", &flip_last_byte(&sealed)?),
            ),
        ];
        for (identity, bindings) in tampered {
            db.unpublish(&token).await?;
            db.publish_with_bindings(&token, &values, &bindings).await?;
            let response = call(
                &family,
                handshake_request(&machine.to_string(), &body(machine, project, None)),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{identity}"
            );
            assert_eq!(
                json_body(response).await,
                json!({"detail": "grant service unavailable"}),
                "{identity}"
            );
        }
        Ok(())
    })
    .await
}

async fn seal_binding(
    store: &SecretStore,
    token: &str,
    key: &str,
    fingerprint: &str,
) -> Result<String> {
    let aad = format!("config-binding:{token}:{key}:{fingerprint}");
    Ok(store.seal(b"falkor-secret", aad.as_bytes()).await?)
}

fn binding(key: &str, fingerprint: &str, sealed: &str) -> Value {
    let mut bindings = serde_json::Map::new();
    bindings.insert(
        key.to_owned(),
        json!({
            "reference": format!("$secret:{key}"),
            "fingerprint": fingerprint,
            "sealed": sealed,
        }),
    );
    Value::Object(bindings)
}

/// Flips the final byte of the sealed token, which is part of the GCM tag.
fn flip_last_byte(sealed: &str) -> Result<String> {
    let mut raw = STANDARD.decode(sealed)?;
    let last = raw
        .last_mut()
        .ok_or_else(|| anyhow!("empty sealed token"))?;
    *last ^= 1;
    Ok(STANDARD.encode(raw))
}

/// A hub URL the interactive DSN cannot render (a keyword-form string with a keyword missing
/// its `=`, which libpq's `conninfo_parse` refuses) refuses the handshake before any principal
/// is issued: no binding and no role is left behind for a grant that was never returned.
#[tokio::test]
async fn unrenderable_hub_url_refuses_before_issuing_a_principal() -> Result<()> {
    database_case(async |db| {
        let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
        let home = daemon_home(
            machine,
            "host=127.0.0.1 port=60892 dbname gobby_test user=gobby_test",
        )?;
        let token = deployment_token(home.path());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_deployment(&token).await?;
        db.publish(&token, &vector_case("loopback_direct")?["values"])
            .await?;
        let family = family(&db.url, home.path())?;

        let response = call(
            &family,
            handshake_request(&machine.to_string(), &body(machine, project, None)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            db.binding_count().await?,
            0,
            "a refused handshake issued a principal"
        );
        Ok(())
    })
    .await
}

/// The gobby-config key that sets the native grant and credential lifetime.
const LIFETIME_KEY: &str = "runtime_grant_lifetime_seconds";

/// A seeded deployment whose published values carry `lifetime` under [`LIFETIME_KEY`].
async fn lifetime_family(
    db: &TestDb,
    lifetime: i64,
) -> Result<(
    Uuid,
    Uuid,
    String,
    tempfile::TempDir,
    gobby_runtime::RuntimeFamily,
)> {
    let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
    let home = daemon_home(machine, &db.url)?;
    let token = deployment_token(home.path());
    db.seed_machine(machine).await?;
    db.seed_project(project).await?;
    db.seed_deployment(&token).await?;
    let mut values = vector_case("loopback_direct")?["values"].clone();
    values[LIFETIME_KEY] = json!(lifetime);
    db.publish(&token, &values).await?;
    let family = family(&db.url, home.path())?;
    Ok((machine, project, token, home, family))
}

/// One interactive role's deadlines: its binding's grant expiry and its `VALID UNTIL`, each as
/// whole epoch seconds and as the exact stored text.
#[derive(Debug, PartialEq)]
struct Deadlines {
    binding: i64,
    role: i64,
    binding_text: String,
    role_text: String,
}

async fn deadlines(db: &TestDb, role: &str) -> Result<Deadlines> {
    let row = db
        .admin()
        .query_one(
            &format!(
                "SELECT floor(extract(epoch FROM pb.expires_at))::bigint, \
                        floor(extract(epoch FROM r.rolvaliduntil))::bigint, \
                        pb.expires_at::text, r.rolvaliduntil::text \
                 FROM \"{}\".principal_bindings AS pb \
                 JOIN pg_roles AS r ON r.rolname::text = pb.role_name::text \
                 WHERE pb.role_name::text = $1",
                db.auth
            ),
            &[&role],
        )
        .await?;
    Ok(Deadlines {
        binding: row.try_get(0)?,
        role: row.try_get(1)?,
        binding_text: row.try_get(2)?,
        role_text: row.try_get(3)?,
    })
}

/// R1 (#27038 5341): an interactive grant, its binding and the new role follow the configured
/// lifetime, and the role outlives the grant by that lifetime (migration 512's slack).
#[tokio::test]
async fn interactive_grant_follows_the_configured_lifetime() -> Result<()> {
    database_case(async |db| {
        let (machine, project, _token, _home, family) = lifetime_family(db, 900).await?;
        let before = unix_now();
        let grant = issue(&family, machine, project).await?;
        let after = unix_now();
        assert_eq!(
            grant.expires_at - grant.issued_at,
            900,
            "the grant lives the configured lifetime"
        );
        let (_, role, _) = interactive(&grant)?;
        let deadlines = deadlines(db, &role).await?;
        assert!(
            (before + 900..=after + 900).contains(&deadlines.binding),
            "the binding expires one configured lifetime after issuance: {deadlines:?}"
        );
        let slack = deadlines.role - deadlines.binding;
        assert!(
            (890..=900).contains(&slack),
            "a new role outlives its grant by the configured lifetime, got + {slack} s"
        );
        Ok(())
    })
    .await
}

/// R1b (#27038 5341): lowering the lifetime is prospective. A reuse after the change signs the
/// shorter grant, while the binding and the role keep the deadline already issued, so neither
/// reconciliation nor the role's expiry ends the earlier grant's access early.
#[tokio::test]
async fn lowered_lifetime_keeps_the_issued_deadlines_on_reuse() -> Result<()> {
    database_case(async |db| {
        let (machine, project, token, _home, family) = lifetime_family(db, 3600).await?;
        let first = issue(&family, machine, project).await?;
        assert_eq!(first.expires_at - first.issued_at, 3600);
        let (_, role, generation) = interactive(&first)?;
        let issued = deadlines(db, &role).await?;

        // The next whole second, so a reuse that moved the binding would show it.
        while unix_now() <= first.issued_at {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        db.set_active_value(&token, LIFETIME_KEY, &json!(900))
            .await?;
        let reused = issue(&family, machine, project).await?;
        let (_, reused_role, reused_generation) = interactive(&reused)?;
        assert_eq!(
            (reused_role.as_str(), reused_generation),
            (role.as_str(), generation),
            "the principal is reused"
        );
        let kept = deadlines(db, &role).await?;
        assert_eq!(
            kept.binding_text, issued.binding_text,
            "a reuse never moves the binding's expiry earlier than a deadline already issued"
        );
        assert_eq!(
            kept.role_text, issued.role_text,
            "a reuse inside the role's life keeps VALID UNTIL"
        );
        assert!(
            reused.expires_at <= unix_now() + 900,
            "the grant issued after the change carries the shorter lifetime"
        );
        assert_eq!(
            first.expires_at - first.issued_at,
            3600,
            "the earlier grant keeps its signed expiry"
        );
        Ok(())
    })
    .await
}
