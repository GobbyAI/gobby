//! Dormant credential settlement and exchange for a kernel-attested hook owner.

use std::{path::PathBuf, sync::Arc};

use axum::{
    Json,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use gobby_core::{
    admission::{
        self, Admission, Caller, PeerClaimant, VerifiedCredentialIssuer, VerifiedSocketPeer,
        verified_credential_issuer, verified_socket_peer,
    },
    capability_signing_key::{CapabilitySigningKey, read_capability_signing_key},
    capability_token::SESSION_TOKEN_KIND,
    postgres_pool::Pool,
    process_identity::recorded_process_is_alive,
    route_family::BoxFut,
    session_credential::{SESSION_SELECTOR_HEADERS, SessionCredential},
};
use gobby_ingress::sessions::{
    cli_claim::{
        CliClaimStore, ProvenCli, StartupPin, StartupPinWriter, create_time_matches, same_process,
    },
    coordinator::StartupKey,
    credential_settlement::CredentialSettlement,
};
use gobby_ingress::{
    ExchangeThreadCredential, ThreadCredentialExchange,
    thread_credential::THREAD_CREDENTIAL_PATH as CODEX_THREAD_CREDENTIAL_PATH,
};
use gobby_workflows::event::SessionSource;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    auth_family::body::AUTH_JSON_BODY_LIMIT,
    codex_thread_hosts::{ThreadHost, ThreadHosts},
    front_door::admission::agent::{AGENT_RUN_HEADER, LIVE_SESSION_STATUSES},
    hook_cli_claim_store::HookCliClaimStore,
};

const TOKEN_LIFETIME_SECONDS: i64 = 24 * 60 * 60;

/// Handle the exchange after front-door admission. The hooks family mounts it through
/// [`ThreadCredentialDoor`].
pub async fn exchange(
    pool: &Pool,
    hub_machine: &str,
    signing_key: Option<&CapabilitySigningKey>,
    request: Request<Body>,
) -> Response {
    let store = SessionCredentialStore::new(pool, hub_machine, signing_key);
    let Some(credential) = exchange_bound(&store, request).await.ok().flatten() else {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"success": false, "error_code": "session_credential_unbound"})),
        )
            .into_response();
    };
    Json(json!({
        "success": true,
        "token": credential.token,
        "session_id": credential.session_id,
        "project_id": credential.project_id,
    }))
    .into_response()
}

/// The daemon's exchange, bound into the hooks family's context as its
/// [`ThreadCredentialExchange`] port.
pub struct ThreadCredentialDoor {
    pool: Arc<Pool>,
    hub: String,
    home: PathBuf,
}

impl ThreadCredentialDoor {
    /// The exchange over `pool` for hub `hub`, reading the signing key under `home`.
    pub fn new(pool: Arc<Pool>, hub: String, home: PathBuf) -> Self {
        Self { pool, hub, home }
    }

    /// This door as the hooks family's port.
    pub fn port(self) -> ThreadCredentialExchange {
        ThreadCredentialExchange::new(Arc::new(self))
    }
}

impl ExchangeThreadCredential for ThreadCredentialDoor {
    fn exchange(&self, request: Request<Body>) -> BoxFut<'_, Response> {
        Box::pin(async move {
            // Read per request, so a rotated key takes effect without a restart.
            let home = self.home.clone();
            let key = tokio::task::spawn_blocking(move || read_capability_signing_key(&home).ok())
                .await
                .ok()
                .flatten();
            exchange(&self.pool, &self.hub, key.as_ref(), request).await
        })
    }
}

async fn exchange_bound(
    store: &SessionCredentialStore<'_>,
    request: Request<Body>,
) -> anyhow::Result<Option<SessionCredential>> {
    let (parts, body) = request.into_parts();
    if parts.method != Method::POST
        || parts.uri.path() != CODEX_THREAD_CREDENTIAL_PATH
        || parts.headers.contains_key(AGENT_RUN_HEADER)
        || SESSION_SELECTOR_HEADERS
            .iter()
            .any(|&name| parts.headers.contains_key(name))
        || store.signing_key.is_none()
    {
        return Ok(None);
    }
    let Admission::Admitted(Caller::ApiKey {
        user_id,
        machine_id,
        ..
    }) = admission::of(&parts)
    else {
        return Ok(None);
    };
    if machine_id != store.hub_machine
        || !matches!(verified_credential_issuer(&parts),
            Some(VerifiedCredentialIssuer::MachineOwner { user_id: issuer }) if issuer == user_id)
    {
        return Ok(None);
    }
    let body: Value = serde_json::from_slice(&to_bytes(body, AUTH_JSON_BODY_LIMIT).await?)?;
    let Some(thread_id) = body
        .get("thread_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let Some(peer) = verified_socket_peer(&parts).await else {
        return Ok(None);
    };
    let Some(host) = store.proven_host(thread_id, &peer).await? else {
        return Ok(None);
    };
    store
        .mint_session_credential(SessionSource::Codex, thread_id, Owner::Worker(host))
        .await
}

/// The dormant hub storage and minting adapter for the ingress settlement port.
pub struct SessionCredentialStore<'a> {
    pool: &'a Pool,
    hub_machine: &'a str,
    signing_key: Option<&'a CapabilitySigningKey>,
}

enum Owner {
    Cli(StartupPin),
    Worker(ThreadHost),
}

impl<'a> SessionCredentialStore<'a> {
    pub fn new(
        pool: &'a Pool,
        hub_machine: &'a str,
        signing_key: Option<&'a CapabilitySigningKey>,
    ) -> Self {
        Self {
            pool,
            hub_machine,
            signing_key,
        }
    }

    fn hosts(&self) -> ThreadHosts<'_> {
        ThreadHosts::new(self.pool, self.hub_machine)
    }

    fn startup_key<'key>(
        &'key self,
        source: SessionSource,
        external_id: &'key str,
    ) -> StartupKey<'key> {
        StartupKey {
            machine_id: self.hub_machine,
            source,
            external_id,
        }
    }

    async fn proven_host(
        &self,
        external_id: &str,
        peer: &VerifiedSocketPeer,
    ) -> anyhow::Result<Option<ThreadHost>> {
        let Some(PeerClaimant::SharedHost { parent_pid, start }) = peer.claimant() else {
            return Ok(None);
        };
        let pid = i32::try_from(*parent_pid)?;
        Ok(self.hosts().thread_host(external_id).await?.filter(|host| {
            host.pid == pid && create_time_matches(start.legacy_seconds(), host.create_time)
        }))
    }

    async fn mint_session_credential(
        &self,
        source: SessionSource,
        external_id: &str,
        owner: Owner,
    ) -> anyhow::Result<Option<SessionCredential>> {
        let Some(key) = self.signing_key else {
            return Ok(None);
        };
        let (host_pid, host_time) = match owner {
            Owner::Worker(host) => (Some(host.pid), Some(host.create_time)),
            Owner::Cli(_) => (None, None),
        };
        // The hosted read rechecks the exact worker row and the absence of a CLI pin
        // while reading the live session, so an earlier worker lookup cannot grant it.
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT s.id, s.project_id, s.terminal_context FROM sessions s
             WHERE s.external_id = $1 AND s.source = $2 AND s.machine_id = $3::text::uuid
               AND s.session_type = 'terminal' AND s.status = ANY($4)
               AND ($5::integer IS NULL OR (
                 EXISTS (SELECT 1 FROM codex_thread_hosts h
                         WHERE h.machine_id = $3 AND h.external_id = $1
                           AND h.host_pid = $5 AND h.host_create_time = $6)
                 AND NOT EXISTS (SELECT 1 FROM session_startup_marks m
                                 WHERE m.machine_id = $3 AND m.source = $2 AND m.external_id = $1
                                   AND m.cli_pid IS NOT NULL)
               ))
             ORDER BY s.created_at DESC, s.id LIMIT 1",
                &[
                    &external_id,
                    &source.as_str(),
                    &self.hub_machine,
                    &&LIVE_SESSION_STATUSES[..],
                    &host_pid,
                    &host_time,
                ],
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        if let Owner::Cli(pin) = owner {
            let context: Option<Value> = row.try_get(2)?;
            if !context
                .as_ref()
                .is_some_and(|context| row_has_cli_owner(context, pin))
            {
                return Ok(None);
            }
        }
        let session_id = row.try_get::<_, Uuid>(0)?.to_string();
        let project_id = row.try_get::<_, Uuid>(1)?.to_string();
        let token = issue_session_token(key, self.hub_machine, &session_id, &project_id)?;
        Ok(Some(SessionCredential {
            token,
            session_id,
            project_id,
            provider_session_id: external_id.to_owned(),
        }))
    }
}

impl CredentialSettlement for SessionCredentialStore<'_> {
    fn settle_cli<'a>(
        &'a self,
        source: &'a str,
        external_id: &'a str,
        owner: &'a ProvenCli,
        start: bool,
    ) -> BoxFut<'a, anyhow::Result<Option<SessionCredential>>> {
        Box::pin(async move {
            let Some(source) = SessionSource::from_wire(source) else {
                return Ok(None);
            };
            let pin = StartupPin {
                cli_pid: owner.cli_pid(),
                cli_create_time: owner.create_time(),
            };
            if start {
                HookCliClaimStore::new(self.pool)
                    .pin_startup(
                        self.startup_key(source, external_id),
                        pin,
                        owner.displaced(),
                    )
                    .await?;
                if source == SessionSource::Codex {
                    let cli = ThreadHost {
                        pid: i32::try_from(pin.cli_pid)?,
                        create_time: pin.cli_create_time,
                    };
                    self.hosts().retire_cli_hold(external_id, cli).await?;
                }
            }
            self.mint_session_credential(source, external_id, Owner::Cli(pin))
                .await
        })
    }

    fn settle_worker<'a>(
        &'a self,
        external_id: &'a str,
        peer: &'a VerifiedSocketPeer,
    ) -> BoxFut<'a, anyhow::Result<Option<SessionCredential>>> {
        Box::pin(async move {
            let Some(host) = self.proven_host(external_id, peer).await? else {
                return Ok(None);
            };
            let pin = HookCliClaimStore::new(self.pool)
                .startup_pin(self.startup_key(SessionSource::Codex, external_id))
                .await?;
            if let Some(pin) = pin
                && tokio::task::spawn_blocking(move || {
                    recorded_process_is_alive(pin.cli_pid, pin.cli_create_time)
                })
                .await?
            {
                self.hosts().unregister(external_id, Some(host)).await?;
                return Ok(None);
            }
            self.mint_session_credential(SessionSource::Codex, external_id, Owner::Worker(host))
                .await
        })
    }
}

fn row_has_cli_owner(context: &Value, pin: StartupPin) -> bool {
    let decoded = context
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let context = decoded.as_ref().unwrap_or(context);
    context
        .get("parent_pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .is_some_and(|pid| same_process(pin, pid, context.get("parent_create_time")))
}

#[derive(Serialize)]
struct SessionClaims<'a> {
    exp: i64,
    iat: i64,
    #[serde(flatten)]
    subject: SessionTokenSubject<'a>,
    machine_id: &'a str,
    project_id: &'a str,
    session_id: &'a str,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum SessionTokenSubject<'a> {
    Session { kind: &'static str },
    Run { agent_run_id: &'a str },
    Managed { managed_execution_id: &'a str },
}

fn issue_session_token(
    key: &CapabilitySigningKey,
    machine_id: &str,
    session_id: &str,
    project_id: &str,
) -> anyhow::Result<String> {
    issue_bound_session_token(
        key,
        (machine_id, session_id, project_id),
        SessionTokenSubject::Session {
            kind: SESSION_TOKEN_KIND,
        },
        TOKEN_LIFETIME_SECONDS,
    )
}

pub(crate) fn issue_bound_session_token(
    key: &CapabilitySigningKey,
    (machine_id, session_id, project_id): (&str, &str, &str),
    subject: SessionTokenSubject<'_>,
    lifetime: i64,
) -> anyhow::Result<String> {
    let iat = chrono::Utc::now().timestamp();
    let claims = SessionClaims {
        exp: iat + lifetime,
        iat,
        subject,
        machine_id,
        project_id,
        session_id,
    };
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?);
    let (token, _) = gobby_runtime::signed::signed_bearer(key, &encoded)?;
    Ok(token)
}

#[cfg(test)]
#[path = "codex_thread_credential/tests.rs"]
mod tests;
