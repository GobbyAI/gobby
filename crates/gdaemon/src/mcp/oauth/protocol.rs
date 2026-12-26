//! OAuth discovery, registration, and token exchange over the checked transport.

use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use regex::Regex;
use reqwest::header::{self, HeaderValue};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::net::{json_body, url};
use super::store::{Metadata, Registration, Resource, Token, retry_delay};
use super::{OAuthError, OAuthService, OAuthTarget};

const HTTP_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CHALLENGE_BYTES: usize = 4096;
const CONTENT_TYPE_FORM: &str = "application/x-www-form-urlencoded";

static RESOURCE_PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|[ ,])resource_metadata\s*=\s*"([^"]+)""#)
        .expect("fixed OAuth challenge expression")
});
static SCOPE_PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|[ ,])scope\s*=\s*"([^"]+)""#).expect("fixed OAuth scope expression")
});

pub(super) struct Discovery {
    pub(super) resource: Resource,
    pub(super) issuer: Url,
    pub(super) metadata: Metadata,
    pub(super) scope: Option<String>,
}

pub(super) async fn discover(target: &OAuthTarget) -> Result<Discovery, OAuthError> {
    let challenge = target
        .client(&target.resource)
        .await?
        .get(target.resource.clone())
        .headers(target.probe_headers.clone())
        .header(header::ACCEPT, "application/json, text/event-stream")
        .timeout(HTTP_TIMEOUT)
        .send()
        .await
        .map_err(|_| OAuthError::Network)?;
    let (advertised, scope) = if challenge.status() == StatusCode::UNAUTHORIZED {
        let challenge = challenge.headers().get_all(header::WWW_AUTHENTICATE);
        let bearer = challenge
            .iter()
            .filter_map(|header| header.to_str().ok())
            .find(|value| {
                value.len() <= MAX_CHALLENGE_BYTES
                    && value
                        .split_ascii_whitespace()
                        .next()
                        .is_some_and(|name| name.eq_ignore_ascii_case("Bearer"))
            });
        let advertised = bearer
            .and_then(|value| RESOURCE_PARAMETER.captures(value))
            .and_then(|captures| captures.get(1))
            .map(|capture| url(capture.as_str()))
            .transpose()?;
        let scope = bearer
            .and_then(|value| SCOPE_PARAMETER.captures(value))
            .and_then(|captures| captures.get(1).map(|value| value.as_str().to_owned()));
        (advertised, scope)
    } else {
        (None, None)
    };
    let resource = discover_resource(target, advertised).await?;
    if url(&resource.resource)? != target.resource {
        return Err(OAuthError::DisallowedEndpoint);
    }
    let issuer = resource
        .authorization_servers
        .as_ref()
        .and_then(|issuers| issuers.first())
        .ok_or(OAuthError::Protocol)
        .and_then(|issuer| url(issuer))?;
    let metadata = discover_issuer(target, &issuer).await?;
    Ok(Discovery {
        resource,
        issuer,
        metadata,
        scope,
    })
}

async fn discover_resource(
    target: &OAuthTarget,
    advertised: Option<Url>,
) -> Result<Resource, OAuthError> {
    if let Some(advertised) = advertised {
        return metadata_doc(target, &advertised)
            .await?
            .ok_or(OAuthError::Protocol);
    }
    let resource_path = target.resource.path().trim_end_matches('/');
    let mut endpoint = well_known(
        &target.resource,
        &format!("/.well-known/oauth-protected-resource{resource_path}"),
    );
    if let Some(resource) = metadata_doc(target, &endpoint).await? {
        return Ok(resource);
    }
    if !resource_path.is_empty() {
        endpoint.set_path("/.well-known/oauth-protected-resource");
        if let Some(resource) = metadata_doc(target, &endpoint).await? {
            return Ok(resource);
        }
    }
    Err(OAuthError::Protocol)
}

pub(super) async fn discover_issuer(
    target: &OAuthTarget,
    issuer: &Url,
) -> Result<Metadata, OAuthError> {
    if issuer.query().is_some() {
        return Err(OAuthError::DisallowedEndpoint);
    }
    let path = issuer.path().trim_end_matches('/');
    let endpoints = [
        well_known(
            issuer,
            &format!("/.well-known/oauth-authorization-server{path}"),
        ),
        well_known(issuer, &format!("/.well-known/openid-configuration{path}")),
        well_known(issuer, &format!("{path}/.well-known/openid-configuration")),
    ];
    for (index, endpoint) in endpoints.iter().enumerate() {
        if index == 2 && path.is_empty() {
            break;
        }
        if let Some(metadata) = metadata_doc::<Metadata>(target, endpoint).await? {
            if url(&metadata.issuer)? != *issuer {
                return Err(OAuthError::DisallowedEndpoint);
            }
            return Ok(metadata);
        }
    }
    Err(OAuthError::Protocol)
}

fn well_known(base: &Url, path: &str) -> Url {
    let mut endpoint = base.clone();
    endpoint.set_path(path);
    endpoint.set_query(None);
    endpoint
}

async fn metadata_doc<T: serde::de::DeserializeOwned>(
    target: &OAuthTarget,
    endpoint: &Url,
) -> Result<Option<T>, OAuthError> {
    let response = target
        .client(endpoint)
        .await?
        .get(endpoint.clone())
        .timeout(HTTP_TIMEOUT)
        .send()
        .await
        .map_err(|_| OAuthError::Network)?;
    match response.status() {
        StatusCode::OK => json_body(response).await.map(Some),
        StatusCode::NOT_FOUND => Ok(None),
        _ => Err(OAuthError::Protocol),
    }
}

pub(super) async fn register(
    service: &OAuthService,
    target: &OAuthTarget,
    metadata: &Metadata,
    redirect: &Url,
    now: f64,
) -> Result<RegistrationReply, OAuthError> {
    let endpoint = metadata
        .registration_endpoint
        .as_deref()
        .ok_or(OAuthError::AuthorizationRequired)
        .and_then(url)?;
    let methods = metadata.token_endpoint_auth_methods_supported.as_deref();
    let method = match methods {
        Some(methods) => ["none", "client_secret_basic", "client_secret_post"]
            .into_iter()
            .find(|candidate| methods.iter().any(|method| method == candidate))
            .ok_or(OAuthError::Protocol)?,
        None => "client_secret_basic",
    };
    let registration = serde_json::json!({
        "client_name": "Gobby",
        "redirect_uris": [redirect.as_str()],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": method,
    });
    let request = target
        .client(&endpoint)
        .await?
        .post(endpoint)
        .header(header::CONTENT_TYPE, "application/json")
        .body(registration.to_string())
        .timeout(HTTP_TIMEOUT);
    service.ensure_authority().await?;
    let response = request.send().await.map_err(|_| OAuthError::Network)?;
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return Ok(RegistrationReply::Backoff {
            kind: if status == StatusCode::TOO_MANY_REQUESTS {
                OAuthError::RateLimited
            } else {
                OAuthError::Protocol
            },
            retry_after: retry_hint(&response, now),
        });
    }
    if !status.is_success() {
        return Err(OAuthError::Protocol);
    }
    let mut client: Registration = json_body(response).await?;
    if client.client_id.is_empty()
        || client.redirect_uris.first().map(String::as_str) != Some(redirect.as_str())
    {
        return Err(OAuthError::Protocol);
    }
    client
        .token_endpoint_auth_method
        .get_or_insert_with(|| method.to_owned());
    client_auth(&client)?;
    Ok(RegistrationReply::Registered(client))
}

pub(super) enum RegistrationReply {
    Registered(Registration),
    Backoff {
        kind: OAuthError,
        retry_after: Option<f64>,
    },
}

pub(super) fn authorization_url(
    endpoint: &Url,
    target: &OAuthTarget,
    client: &Registration,
    redirect: &Url,
    state: &str,
    verifier: &str,
    scope: Option<&str>,
) -> Result<Url, OAuthError> {
    if endpoint.query_pairs().any(|(name, _)| {
        matches!(
            name.as_ref(),
            "response_type"
                | "client_id"
                | "redirect_uri"
                | "code_challenge"
                | "code_challenge_method"
                | "state"
                | "resource"
                | "scope"
        )
    }) {
        return Err(OAuthError::DisallowedEndpoint);
    }
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut authorize = endpoint.clone();
    {
        let mut query = authorize.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &client.client_id)
            .append_pair("redirect_uri", redirect.as_str())
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state)
            .append_pair("resource", target.resource.as_str());
        if let Some(scope) = scope {
            query.append_pair("scope", scope);
        }
    }
    Ok(authorize)
}

pub(super) enum Grant<'a> {
    AuthorizationCode {
        code: &'a str,
        verifier: &'a str,
        redirect: &'a Url,
    },
    Refresh(&'a str),
}

pub(super) enum TokenReply {
    Granted(Token),
    Denied,
    Failure {
        kind: OAuthError,
        retry_after: Option<f64>,
    },
}

enum ClientAuth<'a> {
    None,
    Basic(HeaderValue),
    Post(&'a str),
}

fn client_auth(client: &Registration) -> Result<ClientAuth<'_>, OAuthError> {
    match (
        client.token_endpoint_auth_method.as_deref(),
        client.client_secret.as_deref(),
    ) {
        (Some("none"), _) | (None, None) => Ok(ClientAuth::None),
        (Some("client_secret_post"), Some(secret)) if !secret.is_empty() => {
            Ok(ClientAuth::Post(secret))
        }
        (Some("client_secret_basic") | None, Some(secret)) if !secret.is_empty() => {
            let user: String =
                form_urlencoded::byte_serialize(client.client_id.as_bytes()).collect();
            let secret: String = form_urlencoded::byte_serialize(secret.as_bytes()).collect();
            let encoded = STANDARD.encode(format!("{user}:{secret}"));
            let mut header = HeaderValue::from_str(&format!("Basic {encoded}"))
                .map_err(|_| OAuthError::Protocol)?;
            header.set_sensitive(true);
            Ok(ClientAuth::Basic(header))
        }
        _ => Err(OAuthError::Protocol),
    }
}

pub(super) async fn token(
    service: &OAuthService,
    target: &OAuthTarget,
    endpoint: &Url,
    client: &Registration,
    grant: Grant<'_>,
    now: f64,
) -> Result<TokenReply, OAuthError> {
    let auth = client_auth(client)?;
    let body = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("resource", target.resource.as_str());
        match grant {
            Grant::AuthorizationCode {
                code,
                verifier,
                redirect,
            } => {
                form.append_pair("grant_type", "authorization_code")
                    .append_pair("code", code)
                    .append_pair("code_verifier", verifier)
                    .append_pair("redirect_uri", redirect.as_str());
            }
            Grant::Refresh(refresh) => {
                form.append_pair("grant_type", "refresh_token")
                    .append_pair("refresh_token", refresh);
            }
        }
        match &auth {
            ClientAuth::None => {
                form.append_pair("client_id", &client.client_id);
            }
            ClientAuth::Post(secret) => {
                form.append_pair("client_id", &client.client_id)
                    .append_pair("client_secret", secret);
            }
            ClientAuth::Basic(_) => {}
        }
        form.finish()
    };
    let mut request = target
        .client(endpoint)
        .await?
        .post(endpoint.clone())
        .header(header::CONTENT_TYPE, CONTENT_TYPE_FORM)
        .body(body)
        .timeout(HTTP_TIMEOUT);
    if let ClientAuth::Basic(header) = auth {
        request = request.header(header::AUTHORIZATION, header);
    }
    service.ensure_authority().await?;
    let response = request.send().await.map_err(|_| OAuthError::Network)?;
    let status = response.status();
    if status.is_success() {
        let token: Token = json_body(response).await?;
        if token.access_token.is_empty() || !token.token_type.eq_ignore_ascii_case("bearer") {
            return Err(OAuthError::Protocol);
        }
        return Ok(TokenReply::Granted(token));
    }
    let retry_after = retry_hint(&response, now);
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Ok(TokenReply::Failure {
            kind: OAuthError::RateLimited,
            retry_after,
        });
    }
    if matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED)
        && json_body::<ErrorResponse>(response)
            .await
            .ok()
            .is_some_and(|failure| {
                matches!(
                    failure.error.as_str(),
                    "invalid_grant" | "interaction_required" | "consent_required"
                ) || failure
                    .error_description
                    .as_deref()
                    .is_some_and(|description| description.to_ascii_lowercase().contains("revoked"))
            })
    {
        return Ok(TokenReply::Denied);
    }
    Ok(TokenReply::Failure {
        kind: OAuthError::Protocol,
        retry_after,
    })
}

fn retry_hint(response: &reqwest::Response, now: f64) -> Option<f64> {
    response
        .headers()
        .get(header::RETRY_AFTER)
        .or_else(|| response.headers().get("x-retry-after"))
        .and_then(|header| header.to_str().ok())
        .filter(|value| value.len() <= 64)
        .and_then(|value| retry_delay(value, now))
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: String,
    error_description: Option<String>,
}
