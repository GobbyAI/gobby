//! Dormant native OAuth for external MCP resources. Only the explicit login path opens a browser.

mod callback;
pub mod cli;
mod net;
mod protocol;
mod store;

use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::write_fence::WriteFence;
use gobby_runtime::secrets::SecretStore;
use reqwest::header::{AUTHORIZATION, HOST, HeaderMap, HeaderValue};
use reqwest::{Request, Response, StatusCode, Url};
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use callback::{Callback, CallbackReply};
use protocol::{Grant, RegistrationReply, TokenReply};
use store::{Record, Token};

/// The stored server identity and its bearer-token resource origin.
pub struct OAuthTarget {
    project: Uuid,
    server: Uuid,
    configured_url: String,
    resource: Url,
    probe_headers: HeaderMap,
}

impl OAuthTarget {
    pub fn new(project: Uuid, server: Uuid, resource: Url) -> Self {
        Self {
            project,
            server,
            configured_url: resource.as_str().to_owned(),
            resource,
            probe_headers: HeaderMap::new(),
        }
    }

    /// Preserve the stored URL spelling used by the Python record's identity.
    pub fn from_config(
        project: Uuid,
        server: Uuid,
        configured_url: &str,
    ) -> Result<Self, OAuthError> {
        let resource = net::url(configured_url)?;
        Ok(Self {
            project,
            server,
            configured_url: configured_url.to_owned(),
            resource,
            probe_headers: HeaderMap::new(),
        })
    }
}

/// Safe error classes. Errors intentionally carry no provider-controlled text or URLs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthError {
    AuthorizationRequired,
    Callback,
    CallbackExpired,
    ConsentDenied,
    DisallowedEndpoint,
    LockTimeout,
    Network,
    Protocol,
    RateLimited,
    StaleLease,
    Storage,
}

impl fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::AuthorizationRequired => "interactive MCP OAuth authorization is required",
            Self::Callback => "could not complete the local OAuth callback",
            Self::CallbackExpired => "OAuth authorization timed out",
            Self::ConsentDenied => "OAuth authorization was declined",
            Self::DisallowedEndpoint => "OAuth endpoint failed the destination policy",
            Self::LockTimeout => "another process is updating the OAuth authorization",
            Self::Network => "OAuth endpoint could not be reached",
            Self::Protocol => "OAuth endpoint returned an unusable response",
            Self::RateLimited => "OAuth endpoint requested a retry delay",
            Self::StaleLease => "the OAuth write lease is no longer current",
            Self::Storage => "could not access the encrypted OAuth record",
        })
    }
}

impl std::error::Error for OAuthError {}

/// A response that does not expose provider-controlled headers through Debug.
pub struct OAuthResponse(Response);

impl OAuthResponse {
    pub fn status(&self) -> StatusCode {
        self.0.status()
    }

    /// Send the response to the downstream MCP protocol decoder.
    pub fn into_response(self) -> Response {
        self.0
    }
}

impl fmt::Debug for OAuthResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthResponse")
            .field("status", &self.status())
            .finish()
    }
}

/// OAuth service for an existing lease and its encrypted store. It starts no work itself.
pub struct OAuthService {
    pool: Arc<Pool>,
    secrets: SecretStore,
    fence: WriteFence,
    cli_lease: Option<cli::ObservedLease>,
    // A refresh reserves a dedicated PostgreSQL session while the encrypted store uses a
    // separate checkout. One exchange per service avoids consuming all of its pool's slots.
    exchange: Mutex<()>,
}

impl OAuthService {
    pub fn new(pool: Arc<Pool>, home: PathBuf, fence: WriteFence) -> Self {
        let secrets = SecretStore::new(Arc::clone(&pool), home);
        Self {
            pool,
            secrets,
            fence,
            cli_lease: None,
            exchange: Mutex::new(()),
        }
    }

    /// Run an explicit operator login. The browser callback receives only the authorization URL.
    pub async fn login<F, Fut>(
        &self,
        target: &OAuthTarget,
        timeout: Duration,
        open_browser: F,
    ) -> Result<(), OAuthError>
    where
        F: FnOnce(Url) -> Fut,
        Fut: Future<Output = io::Result<()>>,
    {
        tokio::time::timeout(timeout, self.login_until(target, open_browser))
            .await
            .map_err(|_| OAuthError::CallbackExpired)?
    }

    async fn login_until<F, Fut>(
        &self,
        target: &OAuthTarget,
        open_browser: F,
    ) -> Result<(), OAuthError>
    where
        F: FnOnce(Url) -> Fut,
        Fut: Future<Output = io::Result<()>>,
    {
        let _slot = self.exchange.lock().await;
        self.ensure_authority().await?;
        let _identity = self.lock_identity(target).await?;
        let mut state = self.load(target).await?;
        if state.tokens.is_none()
            && state
                .retry_not_before
                .is_some_and(|deadline| deadline > now())
        {
            return Err(OAuthError::RateLimited);
        }
        let saved_redirect = state
            .client
            .as_ref()
            .map(|client| {
                client
                    .redirect_uris
                    .first()
                    .map(String::as_str)
                    .ok_or(OAuthError::Callback)
            })
            .transpose()?;
        let callback = Callback::bind(saved_redirect).await?;
        let discovery = protocol::discover(target).await?;
        if state.client.is_some()
            && let Some(previous_issuer) = stored_issuer(&state)
            && net::url(previous_issuer)? != discovery.issuer
        {
            return Err(OAuthError::AuthorizationRequired);
        }
        if discovery
            .metadata
            .code_challenge_methods_supported
            .as_ref()
            .is_none_or(|methods| !methods.iter().any(|method| method == "S256"))
        {
            return Err(OAuthError::Protocol);
        }
        let authorization_endpoint = net::url(&discovery.metadata.authorization_endpoint)?;
        let token_endpoint = net::url(&discovery.metadata.token_endpoint)?;
        // Authorization runs in the browser. Check the discovered address before handing it
        // off, even though only the Rust client makes requests that carry credentials.
        target.client(&authorization_endpoint).await?;
        let new_client = state.client.is_none();
        if new_client {
            let time = now();
            match protocol::register(self, target, &discovery.metadata, &callback.uri, time).await?
            {
                RegistrationReply::Registered(client) => state.client = Some(client),
                RegistrationReply::Backoff { kind, retry_after } => {
                    state.backoff(retry_after, time);
                    self.save(target, &state).await?;
                    return Err(kind);
                }
            }
        }
        state.issuer = Some(discovery.issuer.as_str().to_owned());
        state.resource = Some(discovery.resource);
        state.metadata = Some(discovery.metadata);
        if new_client {
            state.tokens = None;
            state.expires_at = None;
            self.save(target, &state).await?;
        }
        let client = state
            .client
            .as_ref()
            .ok_or(OAuthError::AuthorizationRequired)?;
        let verifier = callback::nonce()?;
        let nonce = callback::nonce()?;
        let authorization = protocol::authorization_url(
            &authorization_endpoint,
            target,
            client,
            &callback.uri,
            &nonce,
            &verifier,
            discovery.scope.as_deref(),
        )?;
        let require_issuer = state.metadata.as_ref().is_some_and(|metadata| {
            metadata.authorization_response_iss_parameter_supported == Some(true)
        });
        let (callback_reply, ()) = tokio::try_join!(
            callback.wait(&nonce, &discovery.issuer, require_issuer),
            async {
                open_browser(authorization)
                    .await
                    .map_err(|_| OAuthError::Callback)
            },
        )?;
        let CallbackReply::Authorized(code) = callback_reply else {
            return Err(OAuthError::ConsentDenied);
        };
        match protocol::token(
            self,
            target,
            &token_endpoint,
            client,
            Grant::AuthorizationCode {
                code: &code,
                verifier: &verifier,
                redirect: &callback.uri,
            },
            now(),
        )
        .await?
        {
            TokenReply::Granted(tokens) => {
                state.replace_tokens(tokens, now(), false);
                self.save(target, &state).await
            }
            TokenReply::Denied => Err(OAuthError::ConsentDenied),
            TokenReply::Failure { kind, .. } => Err(kind),
        }
    }

    /// Refresh a registered, due authorization under the Python-compatible identity lock.
    pub async fn refresh_due(&self, target: &OAuthTarget, time: f64) -> Result<bool, OAuthError> {
        self.refresh(target, time, None).await
    }

    async fn refresh(
        &self,
        target: &OAuthTarget,
        time: f64,
        rejected: Option<&str>,
    ) -> Result<bool, OAuthError> {
        let _slot = self.exchange.lock().await;
        let _identity = self.lock_identity(target).await?;
        let mut state = self.load(target).await?;
        let client = state
            .client
            .as_ref()
            .ok_or(OAuthError::AuthorizationRequired)?;
        let tokens = state
            .tokens
            .as_ref()
            .ok_or(OAuthError::AuthorizationRequired)?;
        if !time.is_finite() {
            return Err(OAuthError::Protocol);
        }
        if state.retry_not_before.is_some_and(|retry| retry > time)
            || !rejected.map_or_else(
                || state.refresh_ready(time),
                |token| token == tokens.access_token,
            )
        {
            return Ok(false);
        }
        let refresh = match tokens.refresh_token.as_deref() {
            Some(refresh) => refresh,
            None if rejected.is_none() && state.expires_at.is_none_or(|expires| expires > time) => {
                return Ok(false);
            }
            None => return Err(OAuthError::AuthorizationRequired),
        };
        bound_resource(target, &state)?;
        self.ensure_authority().await?;
        let stored = state
            .metadata
            .as_ref()
            .ok_or(OAuthError::AuthorizationRequired)?;
        let issuer = net::url(stored_issuer(&state).ok_or(OAuthError::AuthorizationRequired)?)?;
        let current = match protocol::discover_issuer(target, &issuer).await {
            Ok(metadata) => metadata,
            Err(error) => {
                state.backoff(None, time);
                self.save(target, &state).await?;
                return Err(error);
            }
        };
        let endpoint = net::url(&stored.token_endpoint)?;
        if net::url(&current.token_endpoint)? != endpoint {
            return Err(OAuthError::AuthorizationRequired);
        }
        match protocol::token(
            self,
            target,
            &endpoint,
            client,
            Grant::Refresh(refresh),
            time,
        )
        .await
        {
            Ok(TokenReply::Granted(replacement)) => {
                let changed = replacement.access_token != tokens.access_token;
                state.replace_tokens(replacement, time, true);
                self.save(target, &state).await?;
                Ok(changed)
            }
            Ok(TokenReply::Denied) => {
                state.tokens = None;
                state.expires_at = None;
                self.save(target, &state).await?;
                Err(OAuthError::AuthorizationRequired)
            }
            Ok(TokenReply::Failure { kind, retry_after }) => {
                state.backoff(retry_after, time);
                self.save(target, &state).await?;
                Err(kind)
            }
            Err(OAuthError::StaleLease) => Err(OAuthError::StaleLease),
            Err(error) => {
                state.backoff(None, time);
                self.save(target, &state).await?;
                Err(error)
            }
        }
    }

    /// Send to the configured origin without redirecting, renewing a stored authorization if needed.
    pub async fn send(
        &self,
        target: &OAuthTarget,
        request: Request,
    ) -> Result<OAuthResponse, OAuthError> {
        if request.url().origin() != target.resource.origin() {
            return Err(OAuthError::DisallowedEndpoint);
        }
        let time = now();
        let mut state = self.load(target).await?;
        if state.expires_at.is_some_and(|expires| expires <= time) {
            self.refresh_due(target, time).await?;
            state = self.load(target).await?;
        }
        let stored = access(target, &state, time)?;
        let replay = request.try_clone();
        let response = self.send_with(target, request, stored).await?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(OAuthResponse(response));
        }
        let Some(replay) = replay else {
            return Err(OAuthError::AuthorizationRequired);
        };
        drop(response);
        let time = now();
        self.refresh(target, time, Some(&stored.access_token))
            .await?;
        let state = self.load(target).await?;
        let fresh = access(target, &state, time)?;
        if fresh.access_token == stored.access_token {
            return Err(OAuthError::AuthorizationRequired);
        }
        let response = self.send_with(target, replay, fresh).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(OAuthError::AuthorizationRequired);
        }
        Ok(OAuthResponse(response))
    }

    async fn send_with(
        &self,
        target: &OAuthTarget,
        mut request: Request,
        token: &Token,
    ) -> Result<Response, OAuthError> {
        let endpoint = target.client(request.url()).await?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token.access_token))
            .map_err(|_| OAuthError::Protocol)?;
        bearer.set_sensitive(true);
        request.headers_mut().remove(HOST);
        request.headers_mut().insert(AUTHORIZATION, bearer);
        endpoint
            .execute(request)
            .await
            .map_err(|_| OAuthError::Network)
    }

    /// Drive the dormant keepalive with a caller-supplied registry snapshot and stop signal.
    pub async fn keepalive(&self, targets: &[OAuthTarget], mut stop: watch::Receiver<bool>) {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if *stop.borrow() {
                return;
            }
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow_and_update() {
                        return;
                    }
                }
                _ = tick.tick() => {
                    for target in targets {
                        if *stop.borrow() || stop.has_changed().is_err() {
                            return;
                        }
                        if let Err(error) = self.refresh_due(target, now()).await {
                            if error == OAuthError::StaleLease {
                                return;
                            }
                            if error != OAuthError::AuthorizationRequired {
                                tracing::warn!(target: "gobby.mcp.oauth", %error, "MCP OAuth keepalive deferred");
                            }
                        }
                    }
                }
            }
        }
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn stored_issuer(state: &Record) -> Option<&str> {
    state.issuer.as_deref().or_else(|| {
        state
            .metadata
            .as_ref()
            .map(|metadata| metadata.issuer.as_str())
    })
}

fn bound_resource(target: &OAuthTarget, state: &Record) -> Result<(), OAuthError> {
    if let Some(resource) = &state.resource
        && net::url(&resource.resource)? != target.resource
    {
        return Err(OAuthError::AuthorizationRequired);
    }
    Ok(())
}

fn access<'a>(target: &OAuthTarget, state: &'a Record, time: f64) -> Result<&'a Token, OAuthError> {
    bound_resource(target, state)?;
    if state.expires_at.is_some_and(|expires| expires <= time) {
        return Err(OAuthError::AuthorizationRequired);
    }
    state
        .tokens
        .as_ref()
        .filter(|token| {
            !token.access_token.is_empty() && token.token_type.eq_ignore_ascii_case("bearer")
        })
        .ok_or(OAuthError::AuthorizationRequired)
}

/// Reads a current bearer for an already admitted operator and the exact stored target.
/// The MCP transport owns submission and never replays an upstream tool call here.
pub(super) async fn stored_bearer(
    secrets: &SecretStore,
    target: &OAuthTarget,
) -> Result<String, OAuthError> {
    let state = store::load_record(secrets, target).await?;
    Ok(access(target, &state, now())?.access_token.clone())
}

pub(super) async fn stored_bearer_in(
    tx: &Transaction<'_>,
    secrets: &SecretStore,
    target: &OAuthTarget,
) -> Result<String, OAuthError> {
    let value = gobby_runtime::secret_write::get_scoped(
        tx,
        secrets,
        &target.record_name(),
        Some(target.project),
    )
    .await
    .map_err(|_| OAuthError::Storage)?;
    let state = store::decode_record(value)?;
    Ok(access(target, &state, now())?.access_token.clone())
}
