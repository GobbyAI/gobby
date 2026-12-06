//! Native `POST /api/runtime/handshake`: an API-key caller's handshake issues the
//! interactive principal, and an agent capability's handshake issues or rotates its managed
//! principal, each with the signed grant its holder presents.
//! Mirrors `src/gobby/runtime_grants/handshake.py::HandshakeService` (`issue_for_operator`,
//! `issue_for_agent`), the route in `src/gobby/servers/routes/runtime_handshake.py` and the
//! factory and issuer in `src/gobby/runner_init/servers.py`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::http::{Extensions, HeaderMap, HeaderValue, Response, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::bootstrap::postgres_database_url_from_bootstrap_file;
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::grant::presentation::sign_grant;
use gobby_core::grant::{
    EXPECTED_API_CONTRACT, GRANT_VERSION, GrantBundle, GrantDeployment, GrantPrincipal,
    MACHINE_HEADER, PostgresCapability, PrincipalKind, deployment_token, expected_schema_identity,
};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError, quote_identifier};
use gobby_core::schema::auth_schema_for;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use crate::RuntimeState;
use crate::active_credentials::open_binding;
use crate::capabilities::capabilities_from_snapshot;
use crate::config::{ActiveState, active_state, json_response};
use crate::conninfo::Conninfo;
use crate::grant::{Fence, grant_unavailable, hub_failed, internal, read_fence, unix_now};
use crate::managed::{
    CredentialError, MaintenanceRenewal, ManagedCredentials, OwnedGrantSigning, OwnerKind,
    ReuseRequest, RotationError, issue_managed_with_retry, renew_maintenance,
};
use crate::notice::{CapabilityExpiryNotice as _, HubNotice};
use crate::secrets::{SecretError, SecretStore};

pub(crate) const GRANT_TTL_SECONDS: i64 = 3600;

/// The managed credential's lifetime `issue_grant_postgres` asks for (runner_init/servers.py:503).
const MANAGED_CREDENTIAL_LIFETIME: Duration = Duration::from_secs(60 * 60);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HandshakeRequest {
    pub(crate) machine_id: String,
    pub(crate) project_id: String,
    pub(crate) session_id: Option<String>,
    pub(crate) code_overlay_project_id: Option<String>,
}

pub(crate) async fn handshake(
    State(state): State<Arc<RuntimeState>>,
    extensions: Extensions,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    match serve(&state, &extensions, &headers, &body).await {
        Ok(reply) => reply,
        Err(reply) => *reply,
    }
}

/// `claims.kind or ("agent_run" if claims.agent_run_id is not None else "tool_chat")`
/// (handshake.py:168).
fn managed_kind(claims: &AgentClaims) -> &str {
    match claims.kind.as_str() {
        "" if claims.agent_run_id.is_some() => "agent_run",
        "" => "tool_chat",
        kind => kind,
    }
}

/// The managed principal a capability's verified claims name.
pub(crate) struct ManagedIdentity<'a> {
    pub(crate) kind: PrincipalKind,
    /// `None` for maintenance.
    owner_kind: Option<OwnerKind>,
    pub(crate) execution: &'a str,
}

/// The checks `issue_for_agent` makes of the claims and the body alone (handshake.py:161-178),
/// or the `claims_mismatch` message.
pub(crate) fn managed_identity<'a>(
    claims: &'a AgentClaims,
    request: &HandshakeRequest,
) -> Result<ManagedIdentity<'a>, &'static str> {
    if claims.machine_id != request.machine_id || claims.project_id != request.project_id {
        return Err("body machine_id/project_id must equal verified claims");
    }
    let (kind, owner_kind) = match managed_kind(claims) {
        "agent_run" => (PrincipalKind::AgentRun, Some(OwnerKind::AgentRun)),
        "tool_chat" => (PrincipalKind::ToolChat, Some(OwnerKind::ToolChat)),
        "maintenance" => (PrincipalKind::Maintenance, None),
        _ => return Err("capability token kind is not managed"),
    };
    // `claims.agent_run_id or claims.managed_execution_id`.
    let execution = claims
        .agent_run_id
        .as_deref()
        .filter(|run| !run.is_empty())
        .or(claims.managed_execution_id.as_deref())
        .ok_or("managed grant requires execution and session identity")?;
    Ok(ManagedIdentity {
        kind,
        owner_kind,
        execution,
    })
}

/// The route (runtime_handshake.py:180-244) after admission: the body, the service
/// (`{"detail": "handshake service unavailable"}` without one), the factory, then the
/// caller's branch.
async fn serve(
    state: &RuntimeState,
    extensions: &Extensions,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Response<Body>, Box<Response<Body>>> {
    let request: HandshakeRequest = serde_json::from_slice(body).map_err(|_| invalid_request())?;
    let Some(pool) = state.pool.as_ref() else {
        return Err(Box::new(handshake_unavailable()));
    };
    let token = deployment_token(&state.home);
    let fence = signing_fence(pool, &token).await?;
    let signing = Signing {
        token: &token,
        fence: &fence,
    };
    match extensions.get::<Admission>() {
        Some(Admission::Admitted(Caller::Agent(claims))) => {
            issue_for_agent(state, pool, signing, claims, &request, Some(claims.exp)).await
        }
        Some(Admission::Admitted(Caller::AgentRenewal(claims))) => {
            let reply = issue_for_agent(state, pool, signing, claims, &request, None).await;
            if let Err(refusal) = &reply
                && refusal.extensions().get::<IssuanceFailed>().is_some()
            {
                HubNotice::new(pool.clone()).report(claims).await;
            }
            reply
        }
        _ => issue_for_operator(state, pool, signing, headers, &request).await,
    }
}

/// Python's `_handshake_factory` (runner_init/servers.py:690-713): the deployment's signing
/// context. Its failures reach the app's catch-all handler (exception_handlers.py:74-134, R11,
/// R47.1): a pool outage answers 503 "Hub temporarily unavailable", and a deployment without a
/// signing context, or any other failure, 500 "Internal server error".
async fn signing_fence(pool: &Pool, token: &str) -> Result<Fence, Box<Response<Body>>> {
    match read_fence(pool, token).await {
        Ok(Some(fence)) if !fence.secret.is_empty() => Ok(fence),
        Ok(_) => Err(Box::new(internal(
            "the active deployment has no grant signing context",
        ))),
        Err(error) => Err(Box::new(hub_failed(error))),
    }
}

/// The deployment a grant is signed for.
#[derive(Clone, Copy)]
struct Signing<'a> {
    token: &'a str,
    fence: &'a Fence,
}

/// `issue_for_operator` (handshake.py:121-146) with `issue_grant_postgres`'s interactive branch.
async fn issue_for_operator(
    state: &RuntimeState,
    pool: &Arc<Pool>,
    signing: Signing<'_>,
    headers: &HeaderMap,
    request: &HandshakeRequest,
) -> Result<Response<Body>, Box<Response<Body>>> {
    let token = signing.token;
    let (local_machine, daemon_machine) = local_machine(&state.home)?;
    let forwarded = headers
        .get(MACHINE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or(local_machine.as_str());
    if forwarded.is_empty() || request.machine_id != forwarded {
        return Err(Box::new(rejection(
            "claims_mismatch",
            "operator machine_id must match the authenticated machine",
        )));
    }
    let Some(project) = admitted_project(pool, &request.project_id).await? else {
        return Err(Box::new(rejection(
            "claims_mismatch",
            "project is not admitted",
        )));
    };
    let overlay = overlay_claim(request.code_overlay_project_id.as_deref(), project)?;
    let session = match request.session_id.as_deref() {
        Some(session) => Some(Uuid::parse_str(session).map_err(|_| credential_failed())?),
        None => None,
    };

    // Everything that can refuse without side effects runs before the principal is issued.
    let (published, hub) = published(state, pool, token).await?;
    let now = unix_now();
    let valid_until = now + GRANT_TTL_SECONDS;
    let principal = Principal {
        token,
        machine: daemon_machine,
        project,
        session,
        overlay,
        expires_at: UNIX_EPOCH
            + Duration::from_secs(u64::try_from(valid_until).unwrap_or_default()),
    };
    let issued = issue_principal(pool, &published.store, &principal, random_password()).await?;
    let dsn = principal_dsn(hub, &issued.role_name, &issued.password);
    let postgres = PostgresCapability::Direct {
        dsn,
        role_name: issued.role_name,
        credential_generation: i64::from(issued.generation),
        valid_until,
    };
    let principal = GrantPrincipal {
        kind: PrincipalKind::Interactive,
        machine_id: request.machine_id.clone(),
        project_id: request.project_id.clone(),
        execution_id: None,
        session_id: request.session_id.clone(),
        code_overlay_project_id: overlay.map(|overlay| overlay.to_string()),
    };
    signed_reply(signing, &published, principal, postgres, now, valid_until)
}

/// What a grant is built from besides its principal: the published runtime state, its opened
/// secrets and the secret store.
struct Published {
    active: ActiveState,
    secrets: BTreeMap<String, Option<String>>,
    store: SecretStore,
}

/// The published state a grant needs and the hub conninfo from the bootstrap file, read before
/// any principal is issued: a missing snapshot
/// or bootstrap database URL is the handshake service unavailable, and a URL libpq would
/// refuse is refused here, so neither leaves a principal behind.
async fn published(
    state: &RuntimeState,
    pool: &Arc<Pool>,
    token: &str,
) -> Result<(Published, Conninfo), Box<Response<Body>>> {
    let active = active_state(pool, token)
        .await
        .map_err(internal)?
        .ok_or_else(handshake_unavailable)?;
    let database_url =
        postgres_database_url_from_bootstrap_file(&state.home.join("bootstrap.yaml"))
            .map_err(internal)?
            .ok_or_else(handshake_unavailable)?;
    let store = SecretStore::new(pool.clone(), state.home.clone());
    let secrets = active_secrets(&store, token, &active).await?;
    let hub = hub_conninfo(&database_url)?;
    Ok((
        Published {
            active,
            secrets,
            store,
        },
        hub,
    ))
}

/// `GrantService.issue` (runtime_grants/service.py:241-269): the grant over the published
/// snapshot, signed with the deployment's secret, in the route's no-store envelope.
fn signed_reply(
    signing: Signing<'_>,
    published: &Published,
    principal: GrantPrincipal,
    postgres: PostgresCapability,
    issued_at: i64,
    expires_at: i64,
) -> Result<Response<Body>, Box<Response<Body>>> {
    let capabilities = capabilities_from_snapshot(
        &published.active.document.active_values,
        &published.secrets,
        postgres,
    );
    let grant = GrantBundle {
        version: GRANT_VERSION,
        api_contract: EXPECTED_API_CONTRACT,
        config_revision: published.active.revision,
        deployment: GrantDeployment {
            token: signing.token.to_owned(),
            fencing_epoch: signing.fence.epoch,
        },
        schema_identity: expected_schema_identity(),
        principal,
        capabilities,
        issued_at,
        expires_at,
        payload_checksum: String::new(),
        signature: String::new(),
    };
    let grant = sign_grant(&grant, signing.fence.secret.as_bytes()).map_err(internal)?;
    let mut reply = json_response(
        StatusCode::OK,
        json!({
            "grant": grant,
            "deployment_token": signing.token,
            "fencing_epoch": signing.fence.epoch,
        }),
    );
    reply
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(reply)
}

/// `issue_for_agent` (handshake.py:148-178) with `issue_grant_postgres`'s managed branch
/// (runner_init/servers.py:540-574): the body names the claims' machine and project, the kind
/// is managed, the execution and session come from the claims (never the body), and the
/// principal is issued, reused or rotated by `_issue_managed_with_retry`. The grant lives at
/// most an hour, the remaining lifetime of a token that expires at `token_exp` and the
/// credential's (handshake.py:222-229). A renewal's token has expired and bounds nothing.
///
/// A maintenance capability renews its own live principal ([`renew_maintenance`]) and every
/// refusal of it is `credential_issuance_failed` (R27). Its grant names no session, as Python's,
/// and the overlay of the binding it speaks for.
async fn issue_for_agent(
    state: &RuntimeState,
    pool: &Arc<Pool>,
    signing: Signing<'_>,
    claims: &AgentClaims,
    request: &HandshakeRequest,
    token_exp: Option<i64>,
) -> Result<Response<Body>, Box<Response<Body>>> {
    let ManagedIdentity {
        kind,
        owner_kind,
        execution,
    } = managed_identity(claims, request)
        .map_err(|message| Box::new(rejection("claims_mismatch", message)))?;

    let (published, hub) = published(state, pool, signing.token).await?;
    let (_, daemon_machine) = local_machine(&state.home)?;
    let (Ok(execution_id), Ok(session_id), Ok(project_id)) = (
        Uuid::parse_str(execution),
        Uuid::parse_str(&claims.session_id),
        Uuid::parse_str(&claims.project_id),
    ) else {
        return Err(Box::new(credential_failed()));
    };
    let credentials = Arc::new(ManagedCredentials::new(
        pool.clone(),
        hub.render(),
        daemon_machine,
        managed_runtime_root(&state.home),
    ));
    let launch_signing = OwnedGrantSigning {
        deployment_token: signing.token.to_owned(),
        fencing_epoch: signing.fence.epoch,
        signing_secret: signing.fence.secret.clone(),
        signing_key: read_capability_signing_key(&state.home)
            .ok()
            .map(|key| key.as_bytes().to_vec()),
    };
    let expires_at = SystemTime::now() + MANAGED_CREDENTIAL_LIFETIME;
    let (credential, overlay) = if let Some(owner_kind) = owner_kind {
        let credential = issue_managed_with_retry(
            credentials,
            ReuseRequest {
                managed_execution_id: execution_id,
                owner_kind,
                session_id,
                project_id,
            },
            expires_at,
            Some(launch_signing),
        )
        .await
        .map_err(|error| Box::new(managed_refusal(&error)))?;
        (credential, None)
    } else {
        let renewal = MaintenanceRenewal {
            managed_execution_id: execution_id,
            project_id,
            machine_id: Uuid::parse_str(&claims.machine_id).map_err(|_| credential_failed())?,
        };
        renew_maintenance(credentials, renewal, expires_at, launch_signing)
            .await
            .map_err(|error| {
                tracing::error!(
                    target: "gobby.runtime",
                    "gdaemon runtime: maintenance renewal failed for {execution_id}: {error}"
                );
                Box::new(credential_failed())
            })?
    };
    let dsn = bootstrap_dsn(&credential.bootstrap_path).ok_or_else(credential_failed)?;
    let valid_until = credential
        .expires_at
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .ok_or_else(credential_failed)?;
    let now = unix_now();
    let ttl = token_exp
        .map_or(GRANT_TTL_SECONDS, |exp| {
            GRANT_TTL_SECONDS.min((exp - now).max(1))
        })
        .min((valid_until - now).max(1));
    let postgres = PostgresCapability::Direct {
        dsn,
        role_name: credential.role_name,
        credential_generation: i64::from(credential.credential_generation),
        valid_until,
    };
    let principal = GrantPrincipal {
        kind,
        machine_id: claims.machine_id.clone(),
        project_id: claims.project_id.clone(),
        execution_id: Some(execution.to_owned()),
        session_id: owner_kind.map(|_| claims.session_id.clone()),
        code_overlay_project_id: overlay.map(|overlay| overlay.to_string()),
    };
    signed_reply(
        signing,
        &published,
        principal,
        postgres,
        now,
        (now + ttl).min(valid_until),
    )
}

/// `<gobby home>/runtime/managed-executions` (runner_init/storage.py:218-222).
pub(crate) fn managed_runtime_root(home: &Path) -> PathBuf {
    home.join("runtime").join("managed-executions")
}

/// `_managed_bootstrap_dsn` (runner_init/servers.py:674-676): the bootstrap's `database_url`.
fn bootstrap_dsn(bootstrap_path: &Path) -> Option<String> {
    let payload: Value = serde_json::from_slice(&std::fs::read(bootstrap_path).ok()?).ok()?;
    payload["database_url"].as_str().map(str::to_owned)
}

/// `issue_grant_postgres`'s `except` arms (runner_init/servers.py:558-574): an authorization
/// refusal is a claim mismatch with its message, anything else the generic issuance failure.
fn managed_refusal(error: &RotationError) -> Response<Body> {
    match error {
        RotationError::Authorization(_)
        | RotationError::Credential(CredentialError::Authorization) => {
            rejection("claims_mismatch", &error.to_string())
        }
        _ => {
            tracing::error!(
                target: "gobby.runtime",
                "gdaemon runtime: grant credential issuance failed: {error}"
            );
            credential_failed()
        }
    }
}

/// The daemon's own machine, as the file and as the UUID the issuer keys on.
fn local_machine(home: &Path) -> Result<(String, Uuid), Box<Response<Body>>> {
    let machine = read_machine_id_from_home(home).map_err(|error| {
        tracing::error!(target: "gobby.runtime", "gdaemon runtime: machine id unreadable: {error}");
        grant_unavailable()
    })?;
    let uuid = Uuid::parse_str(&machine).map_err(|_| grant_unavailable())?;
    Ok((machine, uuid))
}

async fn admitted_project(
    pool: &Pool,
    project_id: &str,
) -> Result<Option<Uuid>, Box<Response<Body>>> {
    let Ok(project) = Uuid::parse_str(project_id) else {
        return Ok(None);
    };
    let client = pool.get().await.map_err(internal)?;
    let admitted = client
        .query_opt(
            "SELECT 1 FROM projects WHERE id = $1::text::uuid AND deleted_at IS NULL",
            &[&project.to_string()],
        )
        .await
        .map_err(internal)?;
    Ok(admitted.map(|_| project))
}

/// Python's `_normalized_overlay_claim`: a UUID that is not the project itself.
fn overlay_claim(claim: Option<&str>, project: Uuid) -> Result<Option<Uuid>, Box<Response<Body>>> {
    let Some(claim) = claim else {
        return Ok(None);
    };
    let overlay = Uuid::parse_str(claim)
        .map_err(|_| rejection("claims_mismatch", "code_overlay_project_id must be a UUID"))?;
    if overlay == project {
        return Err(Box::new(rejection(
            "claims_mismatch",
            "code_overlay_project_id must differ from project_id",
        )));
    }
    Ok(Some(overlay))
}

pub(crate) async fn active_secrets(
    store: &SecretStore,
    token: &str,
    active: &ActiveState,
) -> Result<BTreeMap<String, Option<String>>, Box<Response<Body>>> {
    let mut secrets = BTreeMap::new();
    for (key, binding) in &active.document.active_bindings {
        let plaintext = open_binding(store, token, key, binding)
            .await
            .map_err(|_| grant_unavailable())?
            .map(String::from_utf8)
            .transpose()
            .map_err(internal)?;
        secrets.insert(key.clone(), plaintext);
    }
    Ok(secrets)
}

struct Principal<'a> {
    token: &'a str,
    machine: Uuid,
    project: Uuid,
    session: Option<Uuid>,
    overlay: Option<Uuid>,
    expires_at: SystemTime,
}

impl Principal<'_> {
    fn aad(&self, generation: i32) -> String {
        format!(
            "{}:{}:{}:{generation}",
            self.token, self.machine, self.project
        )
    }
}

struct Issued {
    role_name: String,
    generation: i32,
    password: String,
}

/// A failure inside the issuance transaction: an answer already shaped, or the guarded
/// transaction's own failure (its fence, checkout or commit).
enum IssueError {
    Answer(Box<Response<Body>>),
    Transaction(TransactionError),
}

impl From<TransactionError> for IssueError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

impl From<Box<Response<Body>>> for IssueError {
    fn from(answer: Box<Response<Body>>) -> Self {
        Self::Answer(answer)
    }
}

impl From<Response<Body>> for IssueError {
    fn from(answer: Response<Body>) -> Self {
        Self::Answer(Box::new(answer))
    }
}

impl IssueError {
    /// A statement's server error in the issuer's own terms; any other failure is a
    /// credential failure.
    fn issuer(error: TransactionError) -> Self {
        match error {
            TransactionError::Server(error) => credential_error(error).into(),
            _ => credential_failed().into(),
        }
    }

    fn into_answer(self) -> Box<Response<Body>> {
        match self {
            Self::Answer(answer) => answer,
            Self::Transaction(
                TransactionError::Server(error) | TransactionError::IndeterminateCommit(error),
            ) => Box::new(credential_error(error)),
            Self::Transaction(_) => Box::new(credential_failed()),
        }
    }
}

/// Python's `issue_grant_postgres` for an interactive principal: the daemon heartbeat commits
/// on its own, then one transaction issues or reuses the principal and stores or opens its
/// sealed password. Both are guarded under the lease lifetime's write fence. The advisory
/// lock the issuer takes is held until the material is stored.
async fn issue_principal(
    pool: &Pool,
    store: &SecretStore,
    principal: &Principal<'_>,
    fresh: String,
) -> Result<Issued, Box<Response<Body>>> {
    // Sealing may first create the key material on its own checkout; that happens here,
    // before the issuance transaction holds one.
    store.ensure_ready().await.map_err(secret_failure)?;
    pool.transaction(None, async |transaction| {
        heartbeat_in(transaction, principal).await
    })
    .await
    .map_err(IssueError::into_answer)?;
    pool.transaction(None, async |transaction| {
        issue_in(transaction, store, principal, fresh).await
    })
    .await
    .map_err(IssueError::into_answer)
}

/// Python's `issue_interactive` heartbeat, which commits before the issuance transaction.
async fn heartbeat_in(
    transaction: &Transaction<'_>,
    principal: &Principal<'_>,
) -> Result<(), IssueError> {
    let auth = auth_schema(transaction).await?;
    transaction
        .execute(
            &format!("SELECT {auth}.heartbeat_daemon($1::text::uuid, interval '2 minutes')"),
            &[&principal.machine.to_string()],
        )
        .await
        .map_err(|_| credential_failed())?;
    Ok(())
}

async fn issue_in(
    transaction: &Transaction<'_>,
    store: &SecretStore,
    principal: &Principal<'_>,
    fresh: String,
) -> Result<Issued, IssueError> {
    let auth = auth_schema(transaction).await?;
    let machine = principal.machine.to_string();
    let project = principal.project.to_string();
    let session = principal.session.map(|session| session.to_string());
    let overlay = principal.overlay.map(|overlay| overlay.to_string());
    let row = transaction
        .query_one(
            &format!(
                "SELECT role_name::text, credential_generation, reused \
                 FROM {auth}.issue_or_reuse_interactive_principal(\
                 $1::text, $2::text::uuid, $3::text::uuid, $4::text::uuid, $5, $6::text, $7::text::uuid)"
            ),
            &[
                &principal.token,
                &machine,
                &project,
                &session,
                &principal.expires_at,
                &fresh,
                &overlay,
            ],
        )
        .await
        .map_err(IssueError::issuer)?;
    let role_name: String = row.try_get(0).map_err(internal)?;
    let generation: i32 = row.try_get(1).map_err(internal)?;
    let reused: bool = row.try_get(2).map_err(internal)?;
    let aad = principal.aad(generation);
    let password = if reused {
        let row = transaction
            .query_one(
                &format!(
                    "SELECT ciphertext FROM {auth}.load_interactive_credential_material(\
                     $1::text, $2::text::uuid, $3::text::uuid, $4::integer)"
                ),
                &[&principal.token, &machine, &project, &generation],
            )
            .await
            .map_err(IssueError::issuer)?;
        let ciphertext: String = row.try_get(0).map_err(internal)?;
        let opened = store
            .open_sealed(&ciphertext, aad.as_bytes())
            .await
            .map_err(secret_failure)?;
        String::from_utf8(opened).map_err(|_| credential_failed())?
    } else {
        let ciphertext = store
            .seal(fresh.as_bytes(), aad.as_bytes())
            .await
            .map_err(secret_failure)?;
        let stored: bool = transaction
            .query_one(
                &format!(
                    "SELECT {auth}.replace_interactive_credential_material(\
                     $1::text, $2::text::uuid, $3::text::uuid, $4::integer, $5::text, $6::text)"
                ),
                &[
                    &principal.token,
                    &machine,
                    &project,
                    &generation,
                    &ciphertext,
                    &aad,
                ],
            )
            .await
            .map_err(IssueError::issuer)?
            .try_get(0)
            .map_err(internal)?;
        if !stored {
            return Err(credential_failed().into());
        }
        fresh
    };
    Ok(Issued {
        role_name,
        generation,
        password,
    })
}

async fn auth_schema(transaction: &Transaction<'_>) -> Result<String, Box<Response<Body>>> {
    let row = transaction
        .query_one("SELECT current_schema()::text", &[])
        .await
        .map_err(|_| credential_failed())?;
    let schema: String = row.try_get(0).map_err(|_| credential_failed())?;
    quote_identifier(&auth_schema_for(&schema)).map_err(|_| Box::new(credential_failed()))
}

/// Random 32 bytes, base64url without padding, as Python's `secrets.token_urlsafe(32)`.
pub(crate) fn random_password() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The bootstrap database URL as libpq keywords, with the issued role and password, in the
/// bytes of Python's `_interactive_dsn`: the hub conninfo
/// (`conninfo_with_utc_session_timezone(url)`) parsed again by `conninfo_to_dict`, the role and
/// password set with `dict.update`, and `make_conninfo("", **parsed)`. A URL libpq would refuse
/// is refused; the logged error names only the refusal.
#[cfg(test)]
fn interactive_dsn(
    database_url: &str,
    role: &str,
    password: &str,
) -> Result<String, Box<Response<Body>>> {
    Ok(principal_dsn(hub_conninfo(database_url)?, role, password))
}

/// The hub conninfo the interactive DSN is built from. The handshake parses it before
/// issuing a principal, so a URL libpq would refuse leaves no principal behind.
pub(crate) fn hub_conninfo(database_url: &str) -> Result<Conninfo, Box<Response<Body>>> {
    let mut conninfo = Conninfo::from_url(database_url).map_err(internal)?;
    with_utc_session_timezone(&mut conninfo);
    Ok(conninfo.reparsed())
}

fn principal_dsn(mut conninfo: Conninfo, role: &str, password: &str) -> String {
    conninfo.set("user", role.to_owned());
    conninfo.set("password", password.to_owned());
    conninfo.render()
}

/// Python's `conninfo_with_utc_session_timezone`: the session options gain
/// `-ctimezone=UTC` unless a timezone option is already present, matched case-insensitively.
fn with_utc_session_timezone(conninfo: &mut Conninfo) {
    let options = conninfo.get("options").unwrap_or_default();
    let lowered = options.to_lowercase();
    if lowered.contains("-ctimezone=") || lowered.contains("-c timezone=") {
        return;
    }
    let joined = [options, "-ctimezone=UTC"]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    conninfo.set("options", joined);
}

#[cfg(test)]
#[path = "handshake_dsn_tests.rs"]
mod dsn_tests;

fn rejection(code: &str, message: &str) -> Response<Body> {
    json_response(
        StatusCode::FORBIDDEN,
        json!({"code": code, "error": code, "message": message}),
    )
}

/// Marks the `credential_issuance_failed` refusal, the one a renewal reports to the run's parent.
#[derive(Clone, Copy)]
struct IssuanceFailed;

fn credential_failed() -> Response<Body> {
    let mut refusal = rejection("credential_issuance_failed", "credential issuance failed");
    refusal.extensions_mut().insert(IssuanceFailed);
    refusal
}

/// Issuer refusals of the requested overlay are claim mismatches; anything else in the
/// issuance transaction is a credential failure, as in Python.
fn credential_error(error: tokio_postgres::Error) -> Response<Body> {
    match error.code() {
        Some(code)
            if *code == SqlState::FOREIGN_KEY_VIOLATION
                || *code == SqlState::INVALID_PARAMETER_VALUE =>
        {
            let message = error
                .as_db_error()
                .map_or_else(|| error.to_string(), |db| db.message().to_owned());
            rejection("claims_mismatch", &message)
        }
        _ => credential_failed(),
    }
}

fn secret_failure(error: SecretError) -> Response<Body> {
    match error {
        SecretError::Unavailable | SecretError::KeyFile(_) => grant_unavailable(),
        _ => credential_failed(),
    }
}

fn handshake_unavailable() -> Response<Body> {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "handshake service unavailable"}),
    )
}

fn invalid_request() -> Response<Body> {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail": "invalid handshake request"}),
    )
}
