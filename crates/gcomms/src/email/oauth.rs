//! OAuth token exchange and connection-scoped refresh state for outbound email.

use std::net::SocketAddr;
use std::time::Duration;

use reqwest::{Method, Url, header};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};

use crate::adapter::{AdapterError, SecretLookup};
use crate::platform_http::PlatformHttp;

const DEFAULT_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(15);
const FALLBACK_TTL_SECONDS: u64 = 3600;
const REFRESH_MARGIN_SECONDS: u64 = 60;

pub(super) enum EndpointPolicy {
    Https,
    /// The channel's URL passes the same checks as [`Self::Https`]; the exchange then goes to
    /// this loopback address, at that URL's path.
    HttpsAtLoopback(SocketAddr),
    #[cfg(test)]
    LoopbackHttp,
}

pub(super) struct OAuth {
    endpoint: PlatformHttp,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    cached: Mutex<Option<AccessToken>>,
}

struct AccessToken {
    value: String,
    refresh_at: Instant,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default = "fallback_ttl")]
    expires_in: u64,
}

const fn fallback_ttl() -> u64 {
    FALLBACK_TTL_SECONDS
}

impl OAuth {
    pub(super) fn configured(
        settings: &Map<String, Value>,
        secrets: &dyn SecretLookup,
        policy: EndpointPolicy,
    ) -> Result<Self, AdapterError> {
        let invalid_endpoint =
            || AdapterError::Config("invalid email OAuth token endpoint".to_owned());
        let raw_url = match settings.get("oauth2_token_url") {
            Some(value) => value.as_str().ok_or_else(invalid_endpoint)?,
            None => DEFAULT_TOKEN_ENDPOINT,
        };
        let url = Url::parse(raw_url).map_err(|_| invalid_endpoint())?;
        let permitted_scheme = match policy {
            EndpointPolicy::Https | EndpointPolicy::HttpsAtLoopback(_) => url.scheme() == "https",
            #[cfg(test)]
            EndpointPolicy::LoopbackHttp => {
                url.scheme() == "http" && url.host_str() == Some("127.0.0.1")
            }
        };
        if !permitted_scheme
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid_endpoint());
        }
        let client_id = resolve_secret(secrets, settings.get("oauth2_client_id"), None)?;
        let client_secret = resolve_secret(secrets, settings.get("oauth2_client_secret"), None)?;
        let refresh_token = resolve_secret(secrets, settings.get("oauth2_refresh_token"), None)?;
        let root = match policy {
            EndpointPolicy::HttpsAtLoopback(address) => format!("http://{address}{}", url.path()),
            _ => url.into(),
        };
        let endpoint = PlatformHttp::new("email token exchange", &root, None, EXCHANGE_TIMEOUT)
            .map_err(AdapterError::from)?;
        Ok(Self {
            endpoint,
            client_id,
            client_secret,
            refresh_token,
            cached: Mutex::new(None),
        })
    }

    pub(super) async fn token(&self) -> Result<String, AdapterError> {
        let mut cached = self.cached.lock().await;
        if let Some(token) = cached.as_ref()
            && Instant::now() < token.refresh_at
        {
            return Ok(token.value.clone());
        }
        let refreshed = self.exchange().await?;
        let value = refreshed.value.clone();
        *cached = Some(refreshed);
        Ok(value)
    }

    async fn exchange(&self) -> Result<AccessToken, AdapterError> {
        let body = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", "refresh_token")
                .append_pair("client_id", &self.client_id)
                .append_pair("client_secret", &self.client_secret)
                .append_pair("refresh_token", &self.refresh_token);
            form.finish()
        };
        let response = timeout(
            EXCHANGE_TIMEOUT,
            self.endpoint.send_once(Method::POST, "", |request| {
                request
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(body)
            }),
        )
        .await
        .map_err(|_| AdapterError::Transient("email OAuth token exchange timed out".to_owned()))?
        .map_err(AdapterError::from)?;
        if response.status != 200 {
            return Err(AdapterError::Platform(format!(
                "email OAuth token exchange returned HTTP {}",
                response.status
            )));
        }
        let invalid_response =
            || AdapterError::Platform("invalid email OAuth token response".to_owned());
        let token: TokenResponse =
            serde_json::from_slice(&response.body).map_err(|_| invalid_response())?;
        if token.access_token.trim().is_empty() || token.access_token.chars().any(char::is_control)
        {
            return Err(invalid_response());
        }
        let ttl = token.expires_in.saturating_sub(REFRESH_MARGIN_SECONDS);
        let refresh_at = Instant::now()
            .checked_add(Duration::from_secs(ttl))
            .ok_or_else(invalid_response)?;
        Ok(AccessToken {
            value: token.access_token,
            refresh_at,
        })
    }

    #[cfg(test)]
    pub(super) async fn expire(&self) {
        if let Some(token) = self.cached.lock().await.as_mut() {
            token.refresh_at = Instant::now();
        }
    }

    #[cfg(test)]
    pub(super) async fn seconds_remaining(&self) -> u64 {
        let cached = self.cached.lock().await;
        let token = cached.as_ref().expect("primed OAuth state");
        let remaining = token.refresh_at.saturating_duration_since(Instant::now());
        remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)
    }
}

pub(super) fn resolve_secret(
    secrets: &dyn SecretLookup,
    configured: Option<&Value>,
    default: Option<&str>,
) -> Result<String, AdapterError> {
    let unresolved = || AdapterError::Config("email credential could not be resolved".to_owned());
    let reference = match configured {
        Some(value) => value.as_str(),
        None => default,
    }
    .ok_or_else(unresolved)?;
    let name = reference.strip_prefix("$secret:").unwrap_or(reference);
    if name.trim().is_empty() {
        return Err(unresolved());
    }
    secrets
        .resolve(name)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(unresolved)
}
