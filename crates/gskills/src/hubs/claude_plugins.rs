use serde_json::Value;

use super::{
    HubSkill,
    support::{rows, skill, text},
};

pub(super) fn search_rows(reply: &Value) -> Vec<HubSkill> {
    rows(&reply["skills"])
        .iter()
        .map(|row| {
            let name = text(row, "name");
            skill(
                name.or_else(|| text(row, "id")).unwrap_or_default(),
                name.unwrap_or_default(),
                text(row, "description").unwrap_or_default(),
                None,
                row["stars"].as_f64(),
            )
        })
        .collect()
}

use std::{net::IpAddr, path::Path};

use gobby_core::{
    domain_error::{DomainError, DomainErrorClass},
    invisible_unicode::strip_invisible_unicode,
    route_family::BoxFut,
};
use reqwest::Url;

use super::{
    HubConfig, HubDownload, HubProvider,
    support::{
        FetchError, Http, Request, capacity, default_base, endpoint, unavailable, write_payload,
    },
};

const BASE: &str = "https://claude-plugins.dev";
const RAW_HOST: &str = "raw.githubusercontent.com";
const MAX_RAW_BYTES: usize = 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

pub fn new(config: HubConfig) -> impl HubProvider {
    Client::with_http(config, Http::new())
}

pub(super) struct Client {
    config: HubConfig,
    http: Http,
}

impl Client {
    pub(super) fn with_http(config: HubConfig, http: Http) -> Self {
        Self { config, http }
    }

    async fn query(&self, query: &str, limit: i64) -> Result<Value, DomainError> {
        let base = default_base(self.config.base_url.as_deref(), BASE);
        let mut url = endpoint(base, "api/skills")?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("limit", &limit.to_string());
        let mut request = Request::get(url);
        request.accept = Some("application/json");
        request.bearer = self.config.auth_token.as_deref();
        let reply = self
            .http
            .fetch(request)
            .await
            .map_err(|error| match error {
                FetchError::Request(message) => {
                    unavailable(format!("claude-plugins.dev request failed: {message}"))
                }
                FetchError::TooLarge => {
                    capacity("claude-plugins.dev response exceeded its size limit")
                }
            })?;
        if !reply.status.is_success() {
            return Err(unavailable(format!(
                "claude-plugins.dev API error: {}",
                reply.status.as_u16()
            )));
        }
        let reply = serde_json::from_slice(&reply.body).map_err(|error| {
            unavailable(format!("claude-plugins.dev invalid response: {error}"))
        })?;
        Ok(clean_metadata(reply))
    }

    async fn raw_file(&self, raw_url: &str) -> Result<String, DomainError> {
        let mut url = raw_url
            .parse()
            .map_err(|_| unavailable("Invalid skill download URL"))?;
        for redirects in 0..=MAX_REDIRECTS {
            validate_raw_url(&url)?;
            let mut request = Request::get(url.clone());
            request.limit = MAX_RAW_BYTES;
            let reply = self
                .http
                .fetch(request)
                .await
                .map_err(|error| match error {
                    FetchError::Request(message) => {
                        unavailable(format!("Download failed: {message}"))
                    }
                    FetchError::TooLarge => unavailable("Skill download exceeds size limit"),
                })?;
            match reply.status.as_u16() {
                301 | 302 | 303 | 307 | 308 => {
                    let location = reply
                        .location
                        .ok_or_else(|| unavailable("Skill download redirect has no location"))?;
                    if redirects == MAX_REDIRECTS {
                        return Err(unavailable("Skill download exceeded redirect limit"));
                    }
                    url = url
                        .join(&location)
                        .map_err(|_| unavailable("Invalid skill download URL"))?;
                }
                _ if reply.status.is_success() => {
                    return String::from_utf8(reply.body)
                        .map(|content| strip_invisible_unicode(&content).0)
                        .map_err(|_| unavailable("Skill download is not valid UTF-8"));
                }
                status => return Err(unavailable(format!("Download failed: HTTP {status}"))),
            }
        }
        Err(unavailable("Skill download failed"))
    }
}

impl HubProvider for Client {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: i64,
    ) -> BoxFut<'a, Result<Vec<HubSkill>, DomainError>> {
        Box::pin(async move {
            match self.query(query, limit).await {
                Ok(reply) => Ok(search_rows(&reply)),
                Err(error) if error.class() == DomainErrorClass::Capacity => Err(error),
                Err(_) => Ok(Vec::new()),
            }
        })
    }

    fn download<'a>(
        &'a self,
        slug: &'a str,
        _version: Option<&'a str>,
        target: &'a Path,
    ) -> BoxFut<'a, Result<HubDownload, DomainError>> {
        Box::pin(async move {
            let keywords = slug.replace(['-', '_'], " ");
            let result = self.query(&keywords, 10).await?;
            let row = rows(&result["skills"])
                .iter()
                .find(|row| text(row, "name") == Some(slug))
                .ok_or_else(|| unavailable(format!("Skill '{slug}' not found")))?;
            let raw = &row["metadata"]["rawFileUrl"];
            if raw.is_null() || raw.as_str() == Some("") {
                return Err(unavailable("No download URL available for this skill"));
            }
            let raw = raw
                .as_str()
                .ok_or_else(|| unavailable("Invalid skill download URL"))?;
            let document = self.raw_file(raw).await?;
            write_payload(target, Path::new("SKILL.md"), document.as_bytes())
                .await
                .map_err(|error| unavailable(format!("Download failed: {error}")))?;
            Ok(HubDownload {
                slug: slug.to_owned(),
                path: target.to_path_buf(),
                version: None,
                provenance: None,
            })
        })
    }
}

pub(super) fn validate_raw_url(url: &Url) -> Result<(), DomainError> {
    if url.scheme() != "https" {
        return Err(unavailable("Skill download URL must use HTTPS"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(unavailable(
            "Skill download URL must not contain credentials",
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| unavailable("Skill download URL has no host"))?;
    let address = host.trim_matches(['[', ']']).parse::<IpAddr>();
    if address.is_ok_and(|address| match address {
        IpAddr::V4(address) => {
            address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                || address.is_broadcast()
                || address.is_documentation()
        }
        IpAddr::V6(address) => {
            address.is_unique_local()
                || address.is_loopback()
                || address.is_unicast_link_local()
                || address.is_unspecified()
        }
    }) {
        return Err(unavailable(
            "Skill download URL targets a non-public IP address",
        ));
    }
    if host != RAW_HOST {
        return Err(unavailable(format!(
            "Skill download host is not allowed: {host}"
        )));
    }
    Ok(())
}

fn clean_metadata(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(strip_invisible_unicode(&text).0),
        Value::Array(items) => Value::Array(items.into_iter().map(clean_metadata).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (strip_invisible_unicode(&key).0, clean_metadata(value)))
                .collect(),
        ),
        value => value,
    }
}
