//! Compare mode for `POST /api/runtime/handshake`: the family checks a proxied grant
//! against the request, the fence and a fresh capability computation, and reports a
//! mismatch by JSON pointer only.
//!
//! The proxied response is the native handshake's reply. Python and Rust sign with the
//! same `grant_signing_secret` over the same canonical payload, and the check skips
//! `postgres` on recompute, so a natively issued reply stands in for Python's.

use super::common::{
    CONFIG_REVISION, EPOCH, SECRET, TestDb, call, daemon_home, database_case, family,
    handshake_request, json_body, vector_case,
};
use anyhow::{Result, bail, ensure};
use axum::http::StatusCode;
use axum::http::request::Parts;
use gobby_core::grant::presentation::sign_grant;
use gobby_core::grant::{
    GrantBundle, PostgresCapability, PrincipalKind, QdrantCapability, deployment_token,
};
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_runtime::RuntimeFamily;
use serde_json::{Value, json};
use uuid::Uuid;

/// Runs the family's compare check on a proxied response to `parts` and `request`.
async fn check(
    family: &RuntimeFamily,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    <RuntimeFamily as RouteFamily<()>>::check_proxied(family, parts, request, status, response)
        .await
}

/// A published deployment, its family, and one proxied handshake exchange.
struct Exchange {
    family: RuntimeFamily,
    token: String,
    machine: Uuid,
    request: Value,
    response: Value,
    _home: tempfile::TempDir,
}

impl Exchange {
    async fn issue(db: &TestDb) -> Result<Self> {
        let (machine, project, session) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let home = daemon_home(machine, &db.url)?;
        let token = deployment_token(home.path());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_deployment(&token).await?;
        db.publish(&token, &vector_case("loopback_direct")?["values"])
            .await?;
        let family = family(&db.url, home.path())?;
        let request = json!({
            "machine_id": machine.to_string(),
            "project_id": project.to_string(),
            "session_id": session.to_string(),
        });
        let reply = call(&family, handshake_request(&machine.to_string(), &request)).await;
        ensure!(
            reply.status() == StatusCode::OK,
            "handshake status {}",
            reply.status()
        );
        let response = json_body(reply).await;
        Ok(Self {
            family,
            token,
            machine,
            request,
            response,
            _home: home,
        })
    }

    fn parts(&self, machine_header: &str) -> Parts {
        handshake_request(machine_header, &self.request)
            .into_parts()
            .0
    }

    /// Checks `response` as the proxied 200 reply to `request` from this machine.
    async fn check(&self, request: &[u8], response: &Value) -> Result<ProxiedCheck> {
        let parts = self.parts(&self.machine.to_string());
        Ok(check(
            &self.family,
            &parts,
            request,
            StatusCode::OK,
            &serde_json::to_vec(response)?,
        )
        .await)
    }

    async fn check_untouched(&self) -> Result<ProxiedCheck> {
        self.check(&serde_json::to_vec(&self.request)?, &self.response)
            .await
    }

    async fn check_response(&self, response: &Value) -> Result<ProxiedCheck> {
        self.check(&serde_json::to_vec(&self.request)?, response)
            .await
    }

    /// The reply with its grant edited and signed again with the deployment's secret.
    fn resigned(&self, edit: impl FnOnce(&mut GrantBundle) -> Result<()>) -> Result<Value> {
        let mut grant: GrantBundle = serde_json::from_value(self.response["grant"].clone())?;
        edit(&mut grant)?;
        let mut response = self.response.clone();
        response["grant"] = serde_json::to_value(sign_grant(&grant, SECRET.as_bytes())?)?;
        Ok(response)
    }
}

fn mismatch(pointer: &str) -> ProxiedCheck {
    ProxiedCheck::Mismatch(pointer.to_owned())
}

#[tokio::test]
async fn canonical_overlay_claims_verify() -> Result<()> {
    database_case(async |db| {
        let canonical = "3f2504e0-4f89-11d3-9a0c-0305e82c3301";
        let exchange = Exchange::issue(db).await?;
        // Both issuers put the canonical UUID in the signed grant, even when
        // the request uses another accepted spelling.
        let response = exchange.resigned(|grant| {
            grant.principal.code_overlay_project_id = Some(canonical.to_owned());
            Ok(())
        })?;
        for overlay in [
            "3F2504E0-4F89-11D3-9A0C-0305E82C3301",
            "{3F2504E0-4F89-11D3-9A0C-0305E82C3301}",
            "urn:uuid:3F2504E0-4F89-11D3-9A0C-0305E82C3301",
        ] {
            let mut request = exchange.request.clone();
            request["code_overlay_project_id"] = json!(overlay);
            assert_eq!(
                exchange
                    .check(&serde_json::to_vec(&request)?, &response)
                    .await?,
                ProxiedCheck::Verified
            );

            let mut different = request.clone();
            different["code_overlay_project_id"] = json!(Uuid::new_v4().to_string());
            assert_eq!(
                exchange
                    .check(&serde_json::to_vec(&different)?, &response)
                    .await?,
                mismatch("/grant/principal/code_overlay_project_id")
            );

            let mut invalid = request;
            invalid["code_overlay_project_id"] = json!("invalid-overlay");
            assert_eq!(
                exchange
                    .check(&serde_json::to_vec(&invalid)?, &response)
                    .await?,
                mismatch("/request")
            );
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn python_issued_grant_verifies() -> Result<()> {
    database_case(async |db| {
        let exchange = Exchange::issue(db).await?;
        assert_eq!(exchange.check_untouched().await?, ProxiedCheck::Verified);

        // Only a 200 carries a grant to check.
        let parts = exchange.parts(&exchange.machine.to_string());
        let request = serde_json::to_vec(&exchange.request)?;
        let refused = json!({"code": "claims_mismatch", "error": "claims_mismatch"});
        assert_eq!(
            check(
                &exchange.family,
                &parts,
                &request,
                StatusCode::FORBIDDEN,
                &serde_json::to_vec(&refused)?,
            )
            .await,
            ProxiedCheck::Skipped
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn mismatches_name_the_field_without_values() -> Result<()> {
    database_case(async |db| {
        let exchange = Exchange::issue(db).await?;
        assert_eq!(exchange.check_untouched().await?, ProxiedCheck::Verified);

        // A tampered capability, re-signed so only the recompute catches it.
        let tampered = exchange.resigned(|grant| {
            let QdrantCapability::Direct { url, .. } = &mut grant.capabilities.qdrant else {
                bail!("loopback_direct issues direct qdrant");
            };
            *url = "http://127.0.0.1:6334".to_owned();
            Ok(())
        })?;
        assert_eq!(
            exchange.check_response(&tampered).await?,
            mismatch("/grant/capabilities/qdrant/url")
        );

        // A grant signed for another fencing epoch fails the static checks.
        let stale = exchange.resigned(|grant| {
            grant.deployment.fencing_epoch = EPOCH + 1;
            Ok(())
        })?;
        assert_eq!(
            exchange.check_response(&stale).await?,
            mismatch("/grant/deployment/fencing_epoch")
        );

        // The envelope's epoch must equal the grant's.
        let mut envelope = exchange.response.clone();
        envelope["fencing_epoch"] = json!(EPOCH + 1);
        assert_eq!(
            exchange.check_response(&envelope).await?,
            mismatch("/fencing_epoch")
        );

        // A signature that does not verify under the deployment's secret.
        let mut forged = exchange.response.clone();
        forged["grant"]["signature"] = json!("0".repeat(64));
        assert_eq!(
            exchange.check_response(&forged).await?,
            mismatch("/grant/signature")
        );

        // A lifetime beyond the one-hour issuance window.
        let long_lived = exchange.resigned(|grant| {
            grant.expires_at = grant.issued_at + 3601;
            Ok(())
        })?;
        assert_eq!(
            exchange.check_response(&long_lived).await?,
            mismatch("/grant/expires_at")
        );

        // The principal must carry the request's session claim.
        let mut other_session = exchange.request.clone();
        other_session["session_id"] = json!(Uuid::new_v4().to_string());
        assert_eq!(
            exchange
                .check(&serde_json::to_vec(&other_session)?, &exchange.response)
                .await?,
            mismatch("/grant/principal/session_id")
        );

        // The machine claim comes from the forwarded machine header.
        let parts = exchange.parts(&Uuid::new_v4().to_string());
        assert_eq!(
            check(
                &exchange.family,
                &parts,
                &serde_json::to_vec(&exchange.request)?,
                StatusCode::OK,
                &serde_json::to_vec(&exchange.response)?,
            )
            .await,
            mismatch("/grant/principal/machine_id")
        );

        // A principal of another kind is not the interactive principal requested.
        let managed = exchange.resigned(|grant| {
            grant.principal.kind = PrincipalKind::AgentRun;
            Ok(())
        })?;
        assert_eq!(
            exchange.check_response(&managed).await?,
            mismatch("/grant/principal/kind")
        );

        // An unparseable request body cannot supply the claims.
        assert_eq!(
            exchange.check(b"{not json", &exchange.response).await?,
            mismatch("/request")
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn moved_config_revision_skips() -> Result<()> {
    database_case(async |db| {
        let exchange = Exchange::issue(db).await?;
        assert_eq!(exchange.check_untouched().await?, ProxiedCheck::Verified);

        // An activation landed after issuance: the grant's revision can no longer be
        // recomputed, so the check skips instead of comparing another revision.
        db.set_revision(&exchange.token, CONFIG_REVISION + 1)
            .await?;
        assert_eq!(exchange.check_untouched().await?, ProxiedCheck::Skipped);
        Ok(())
    })
    .await
}

/// R4 (#27038 5341): a proxied handshake answer is Python's, so its expiry is checked against
/// Python's own one-hour issuance (src/gobby/runtime_grants/handshake.py:28) at the same config
/// revision, whatever `runtime_grant_lifetime_seconds` is published: a lowered key refuses no
/// Python grant. A guard on tip; it fails on a verifier that reads the key.
#[tokio::test]
async fn proxied_grant_lifetime_is_the_python_issuers() -> Result<()> {
    database_case(async |db| {
        let exchange = Exchange::issue(db).await?;
        db.set_active_value(
            &exchange.token,
            "runtime_grant_lifetime_seconds",
            &json!(900),
        )
        .await?;
        let python_shaped = |lifetime: i64| {
            exchange.resigned(|grant| {
                let until = grant.issued_at + lifetime;
                grant.expires_at = until;
                if let PostgresCapability::Direct { valid_until, .. } =
                    &mut grant.capabilities.postgres
                {
                    *valid_until = (*valid_until).max(until);
                }
                Ok(())
            })
        };
        assert_eq!(
            exchange.check_response(&python_shaped(3600)?).await?,
            ProxiedCheck::Verified,
            "Python's one-hour grant verifies under a lowered key"
        );
        assert_eq!(
            exchange.check_response(&python_shaped(3601)?).await?,
            mismatch("/grant/expires_at"),
            "a grant past Python's hour is still refused"
        );
        Ok(())
    })
    .await
}

/// Compare for agent callers and the managed challenge (R29): every check reads only, and a
/// reason is a pointer.
#[cfg(unix)]
mod managed {
    use std::fs;

    use anyhow::{Result, anyhow, ensure};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use gobby_core::admission::{Admission, AgentClaims, Caller, Refusal};
    use gobby_core::grant::presentation::sign_grant;
    use gobby_core::grant::{GrantBundle, PostgresCapability, PrincipalKind, deployment_token};
    use gobby_core::route_family::ProxiedCheck;
    use gobby_runtime::RuntimeFamily;
    use gobby_runtime::managed::MaintenanceRequest;
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::super::challenge::{
        MANAGED_CASES, NONCE, challenge, home_with_key, rejection, runtime, signing_key, vector,
    };
    use super::super::common::{CONFIG_REVISION, EPOCH, SECRET, TestDb, database_case};
    use super::super::handshake_maintenance::change;
    use super::super::handshake_managed::{
        Seat, answered, bootstrap_path, caller_request, claimed_body, expiry, manager, run_claims,
        seat, tool_claims,
    };
    use super::super::renewal::notices;
    use super::{check, mismatch};

    /// The check of `response` as Python's answer to `request`, whose body is `body`.
    async fn checked(
        family: &RuntimeFamily,
        request: Request<Body>,
        body: &[u8],
        status: StatusCode,
        response: &Value,
    ) -> Result<ProxiedCheck> {
        let (parts, _) = request.into_parts();
        Ok(check(family, &parts, body, status, &serde_json::to_vec(response)?).await)
    }

    async fn handshake_check(
        seat: &Seat,
        caller: Caller,
        body: &Value,
        status: StatusCode,
        response: &Value,
    ) -> Result<ProxiedCheck> {
        checked(
            &seat.family,
            caller_request(caller, body),
            body.to_string().as_bytes(),
            status,
            response,
        )
        .await
    }

    /// A 200 answer to the caller's own handshake. Python signs the same payload with the same
    /// secret, so a native answer stands in for Python's.
    async fn issued(seat: &Seat, claims: &AgentClaims, body: &Value) -> Result<Value> {
        let (status, _, response) = answered(
            &seat.family,
            caller_request(Caller::Agent(claims.clone()), body),
        )
        .await;
        ensure!(status == StatusCode::OK, "the handshake answered {status}");
        Ok(response)
    }

    fn resigned(response: &Value, edit: impl FnOnce(&mut GrantBundle)) -> Result<Value> {
        let mut grant: GrantBundle = serde_json::from_value(response["grant"].clone())?;
        edit(&mut grant);
        let mut response = response.clone();
        response["grant"] = serde_json::to_value(sign_grant(&grant, SECRET.as_bytes())?)?;
        Ok(response)
    }

    /// Everything a handshake writes: the bindings, the managed roles, the notices and the
    /// execution's bootstrap file.
    async fn written(db: &TestDb, seat: &Seat) -> Result<(String, String, Vec<Value>, Vec<u8>)> {
        let bindings: String = db
            .admin()
            .query_one(
                &format!(
                    "SELECT coalesce(jsonb_agg(to_jsonb(b) ORDER BY b.managed_execution_id, \
                     b.credential_generation), '[]')::text FROM \"{}\".principal_bindings b",
                    db.auth
                ),
                &[],
            )
            .await?
            .try_get(0)?;
        let roles: String = db
            .admin()
            .query_one(
                &format!(
                    "SELECT coalesce(string_agg(r.rolname || r.rolcanlogin::text, ',' \
                     ORDER BY r.rolname), '') \
                     FROM pg_roles r JOIN \"{}\".principal_bindings b ON b.role_name = r.rolname",
                    db.auth
                ),
                &[],
            )
            .await?
            .try_get(0)?;
        let bootstrap = fs::read(bootstrap_path(seat.home.path(), seat.run))?;
        Ok((bindings, roles, notices(db).await?, bootstrap))
    }

    #[tokio::test]
    async fn success_checks_identity_epoch_expiry_envelope() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let claims = run_claims(&seat, 600);
            let body = claimed_body(&claims);
            let response = issued(&seat, &claims, &body).await?;
            let before = written(db, &seat).await?;
            let agent = || Caller::Agent(claims.clone());

            assert_eq!(
                handshake_check(&seat, agent(), &body, StatusCode::OK, &response).await?,
                ProxiedCheck::Verified,
                "an agent_run grant that matches its claims; the body's session is not a claim"
            );

            let other = Uuid::new_v4().to_string();
            let mut wrong_epoch = response.clone();
            wrong_epoch["fencing_epoch"] = json!(EPOCH + 1);
            let mut wrong_token = response.clone();
            wrong_token["deployment_token"] = json!(other);
            let token_exp = claims.exp;
            let rows = [
                (
                    "/grant/principal/kind",
                    resigned(&response, |grant| {
                        grant.principal.kind = PrincipalKind::ToolChat;
                    })?,
                ),
                (
                    "/grant/principal/execution_id",
                    resigned(&response, |grant| {
                        grant.principal.execution_id = Some(other.clone());
                    })?,
                ),
                (
                    "/grant/principal/session_id",
                    resigned(&response, |grant| {
                        grant.principal.session_id = Some(other.clone());
                    })?,
                ),
                (
                    "/grant/principal/machine_id",
                    resigned(&response, |grant| {
                        grant.principal.machine_id.clone_from(&other);
                    })?,
                ),
                (
                    "/grant/principal/code_overlay_project_id",
                    resigned(&response, |grant| {
                        grant.principal.code_overlay_project_id = Some(other.clone());
                    })?,
                ),
                (
                    "/grant/deployment/fencing_epoch",
                    resigned(&response, |grant| {
                        grant.deployment.fencing_epoch = EPOCH + 1;
                    })?,
                ),
                (
                    "/grant/expires_at",
                    resigned(&response, |grant| grant.expires_at = token_exp + 1)?,
                ),
                (
                    "/grant/capabilities/postgres/credential_generation",
                    resigned(&response, |grant| {
                        if let PostgresCapability::Direct {
                            credential_generation,
                            ..
                        } = &mut grant.capabilities.postgres
                        {
                            *credential_generation += 1;
                        }
                    })?,
                ),
                ("/fencing_epoch", wrong_epoch),
                ("/deployment_token", wrong_token),
            ];
            let mut actual = Vec::new();
            let mut expected = Vec::new();
            for (pointer, changed) in &rows {
                actual.push(handshake_check(&seat, agent(), &body, StatusCode::OK, changed).await?);
                expected.push(mismatch(pointer));
            }
            assert_eq!(actual, expected);

            // The token's expiry bounds an agent's grant and not a renewal's.
            let mut expired = claims.clone();
            expired.exp = claims.iat - 60;
            assert_eq!(
                [
                    handshake_check(
                        &seat,
                        Caller::Agent(expired.clone()),
                        &body,
                        StatusCode::OK,
                        &response
                    )
                    .await?,
                    handshake_check(
                        &seat,
                        Caller::AgentRenewal(expired),
                        &body,
                        StatusCode::OK,
                        &response
                    )
                    .await?,
                ],
                [mismatch("/grant/expires_at"), ProxiedCheck::Verified]
            );
            ensure!(
                written(db, &seat).await? == before,
                "a check writes no binding, role, notice or file"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn tool_chat_and_maintenance_grants_verify() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let tool = tool_claims(&seat, Uuid::new_v4(), 600);
            let execution = Uuid::new_v4();
            manager(db, &seat)?
                .issue_maintenance(MaintenanceRequest {
                    managed_execution_id: execution,
                    project_id: seat.project,
                    expires_at: expiry(30),
                    code_overlay_project_id: None,
                })
                .await
                .map_err(|error| anyhow!("issuing the maintenance binding failed: {error}"))?;
            // Issuance takes a registered overlay only, so the binding gets one afterwards.
            change(
                db,
                "UPDATE {auth}.principal_bindings SET code_overlay_project_id = \
                 gen_random_uuid() WHERE managed_execution_id = $1",
                execution,
            )
            .await?;
            let mut maintenance = tool_claims(&seat, execution, 600);
            maintenance.kind = "maintenance".into();
            maintenance.session_id = execution.to_string();

            for claims in [tool, maintenance] {
                let body = claimed_body(&claims);
                let response = issued(&seat, &claims, &body).await?;
                assert_eq!(
                    response["grant"]["principal"]["code_overlay_project_id"].is_string(),
                    claims.kind == "maintenance",
                    "only a maintenance grant names its binding's overlay"
                );
                assert_eq!(
                    handshake_check(
                        &seat,
                        Caller::Agent(claims.clone()),
                        &body,
                        StatusCode::OK,
                        &response
                    )
                    .await?,
                    ProxiedCheck::Verified,
                    "{}",
                    claims.kind
                );
            }
            Ok(())
        })
        .await
    }

    /// A moved revision leaves only the capabilities unchecked.
    #[tokio::test]
    async fn moved_config_revision_still_checks_the_grant() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let claims = run_claims(&seat, 600);
            let body = claimed_body(&claims);
            let response = issued(&seat, &claims, &body).await?;
            let mut forged = response.clone();
            forged["grant"]["signature"] = json!("0".repeat(64));
            let other_session = resigned(&response, |grant| {
                grant.principal.session_id = Some(Uuid::new_v4().to_string());
            })?;
            let late = resigned(&response, |grant| grant.expires_at = claims.exp + 1)?;
            let other_generation = resigned(&response, |grant| {
                if let PostgresCapability::Direct {
                    credential_generation,
                    ..
                } = &mut grant.capabilities.postgres
                {
                    *credential_generation += 1;
                }
            })?;

            db.set_revision(&deployment_token(seat.home.path()), CONFIG_REVISION + 1)
                .await?;
            let mut checks = Vec::new();
            for answer in [&response, &forged, &other_session, &late, &other_generation] {
                let agent = Caller::Agent(claims.clone());
                checks.push(handshake_check(&seat, agent, &body, StatusCode::OK, answer).await?);
            }
            assert_eq!(
                checks,
                [
                    ProxiedCheck::Skipped,
                    mismatch("/grant/signature"),
                    mismatch("/grant/principal/session_id"),
                    mismatch("/grant/expires_at"),
                    mismatch("/grant/capabilities/postgres/credential_generation"),
                ]
            );
            Ok(())
        })
        .await
    }

    /// Python gives a grant one second at least, so a token that expired before issuance still
    /// has a correct answer (R29, as amended).
    #[tokio::test]
    async fn expired_token_allows_a_one_second_grant() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let mut claims = run_claims(&seat, 600);
            let body = claimed_body(&claims);
            let response = issued(&seat, &claims, &body).await?;
            // Issued ahead of the clock, so the short grants have not expired when checked.
            let issued_at = claims.iat + 60;
            claims.exp = issued_at - 1;
            let mut checks = Vec::new();
            for lifetime in [1, 2] {
                let answer = resigned(&response, |grant| {
                    grant.issued_at = issued_at;
                    grant.expires_at = issued_at + lifetime;
                })?;
                let agent = Caller::Agent(claims.clone());
                checks.push(handshake_check(&seat, agent, &body, StatusCode::OK, &answer).await?);
            }
            assert_eq!(
                checks,
                [ProxiedCheck::Verified, mismatch("/grant/expires_at")]
            );
            Ok(())
        })
        .await
    }

    /// The pure checks read no database, so a refusal is compared without one.
    #[tokio::test]
    async fn refusals_are_checked_without_a_pool() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let claims = run_claims(&seat, 600);
            let own = claimed_body(&claims);
            let mut foreign = own.clone();
            foreign["project_id"] = json!(Uuid::new_v4().to_string());
            let family = RuntimeFamily::without_service(seat.home.path().to_owned());
            let mismatched = rejection("claims_mismatch", "any message");
            let failed = rejection("credential_issuance_failed", "credential issuance failed");

            let forbidden = StatusCode::FORBIDDEN;
            let mut checks = Vec::new();
            for (body, status, answer) in [
                (&foreign, forbidden, &mismatched),
                (&foreign, forbidden, &failed),
                (&own, forbidden, &failed),
                (&own, forbidden, &mismatched),
                (&own, StatusCode::OK, &json!({})),
            ] {
                let request = caller_request(Caller::Agent(claims.clone()), body);
                let body = body.to_string();
                checks.push(checked(&family, request, body.as_bytes(), status, answer).await?);
            }
            assert_eq!(
                checks,
                [
                    ProxiedCheck::Verified,
                    mismatch("/code"),
                    ProxiedCheck::Verified,
                    mismatch("/code"),
                    ProxiedCheck::Skipped,
                ]
            );
            Ok(())
        })
        .await
    }

    /// What the check says of each answer Python could have given to one handshake.
    async fn refusals(
        seat: &Seat,
        request: impl Fn() -> Request<Body>,
        body: &str,
        answers: &[(StatusCode, Value)],
    ) -> Result<Vec<ProxiedCheck>> {
        let mut checks = Vec::new();
        for (status, response) in answers {
            checks
                .push(checked(&seat.family, request(), body.as_bytes(), *status, response).await?);
        }
        Ok(checks)
    }

    #[tokio::test]
    async fn refusals_match_the_pure_checks() -> Result<()> {
        database_case(async |db| {
            let seat = seat(db).await?;
            let claims = run_claims(&seat, 600);
            let own = claimed_body(&claims);
            let mut foreign = own.clone();
            foreign["project_id"] = json!(Uuid::new_v4().to_string());
            let mut unmanaged = claims.clone();
            unmanaged.kind = "session".into();
            let mut unowned = claims.clone();
            unowned.kind = "agent_run".into();
            unowned.agent_run_id = None;

            let mismatched = (
                StatusCode::FORBIDDEN,
                rejection("claims_mismatch", "any message"),
            );
            let failed = (
                StatusCode::FORBIDDEN,
                rejection("credential_issuance_failed", "credential issuance failed"),
            );
            let broken = (StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": "x"}));
            let granted = (StatusCode::OK, json!({}));
            let invalid = (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": []}));

            // The claims decide the refusal.
            for (caller, body) in [(&claims, &foreign), (&unmanaged, &own), (&unowned, &own)] {
                assert_eq!(
                    refusals(
                        &seat,
                        || caller_request(Caller::Agent(caller.clone()), body),
                        &body.to_string(),
                        &[
                            mismatched.clone(),
                            failed.clone(),
                            broken.clone(),
                            granted.clone()
                        ],
                    )
                    .await?,
                    [
                        ProxiedCheck::Verified,
                        mismatch("/code"),
                        mismatch("/status"),
                        mismatch("/status"),
                    ],
                    "kind {:?}",
                    caller.kind
                );
            }
            // The claims pass, so only an issuance failure may refuse.
            assert_eq!(
                refusals(
                    &seat,
                    || caller_request(Caller::AgentRenewal(claims.clone()), &own),
                    &own.to_string(),
                    &[failed.clone(), mismatched.clone(), broken.clone()],
                )
                .await?,
                [
                    ProxiedCheck::Verified,
                    mismatch("/code"),
                    mismatch("/status"),
                ]
            );
            // The body is none the handshake takes.
            assert_eq!(
                refusals(
                    &seat,
                    || caller_request(Caller::Agent(claims.clone()), &own),
                    "{not json",
                    &[invalid.clone(), failed.clone()],
                )
                .await?,
                [ProxiedCheck::Verified, mismatch("/status")]
            );
            // Admission refused the caller.
            let refused = || {
                let mut request = caller_request(Caller::Agent(claims.clone()), &own);
                request
                    .extensions_mut()
                    .insert(Admission::Rejected(Refusal {
                        status: StatusCode::UNAUTHORIZED,
                        code: Some("capability_invalid"),
                        message: "Request rejected".into(),
                    }));
                request
            };
            let answer = |code: &str| json!({"error": "Request rejected", "code": code});
            assert_eq!(
                refusals(
                    &seat,
                    refused,
                    &own.to_string(),
                    &[
                        (StatusCode::UNAUTHORIZED, answer("capability_invalid")),
                        (StatusCode::UNAUTHORIZED, answer("capability_expired")),
                        failed,
                    ],
                )
                .await?,
                [
                    ProxiedCheck::Verified,
                    mismatch("/code"),
                    mismatch("/status"),
                ]
            );
            assert_eq!(db.binding_count().await?, 0, "a check issues nothing");
            assert_eq!(notices(db).await?, Vec::<Value>::new());
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn reasons_are_pointers_only() -> Result<()> {
        // Text in a wrong answer that no reason may repeat, as a value or as a key.
        const CANARY: &str = "canary-value";
        let home = home_with_key(&signing_key()?)?;
        let family = runtime(home.path())?;
        for name in MANAGED_CASES {
            let vector = vector(name)?;
            let body = json!({"nonce": NONCE, "kind": "managed", "claims": vector.claims});
            let mut unclaimed = body.clone();
            unclaimed["claims"]["machine_id"] = json!("");
            let refused = rejection("claims_mismatch", "challenge claims missing machine_id");
            let forbidden = StatusCode::FORBIDDEN;
            let rows = [
                (
                    &body,
                    StatusCode::OK,
                    json!({"proof": vector.proof}),
                    ProxiedCheck::Verified,
                ),
                (
                    &body,
                    StatusCode::OK,
                    json!({"proof": CANARY}),
                    mismatch("/proof"),
                ),
                (
                    &body,
                    StatusCode::OK,
                    json!({"proof": vector.proof, CANARY: CANARY}),
                    mismatch("/response"),
                ),
                (&body, StatusCode::OK, json!(CANARY), mismatch("/proof")),
                (&body, forbidden, refused.clone(), mismatch("/status")),
                (&unclaimed, forbidden, refused, ProxiedCheck::Verified),
                (
                    &unclaimed,
                    forbidden,
                    rejection(CANARY, CANARY),
                    mismatch("/code"),
                ),
                (
                    &unclaimed,
                    forbidden,
                    rejection("claims_mismatch", CANARY),
                    mismatch("/message"),
                ),
            ];
            let mut actual = Vec::new();
            let mut expected = Vec::new();
            for (body, status, response, outcome) in rows {
                actual.push(
                    checked(
                        &family,
                        challenge(body, None),
                        body.to_string().as_bytes(),
                        status,
                        &response,
                    )
                    .await?,
                );
                expected.push(outcome);
            }
            assert_eq!(actual, expected, "{name}");
            let (parts, _) = challenge(&body, None).into_parts();
            assert_eq!(
                check(
                    &family,
                    &parts,
                    body.to_string().as_bytes(),
                    StatusCode::OK,
                    CANARY.as_bytes(),
                )
                .await,
                mismatch("/response"),
                "{name}: an answer that is no JSON"
            );
        }
        Ok(())
    }
}
