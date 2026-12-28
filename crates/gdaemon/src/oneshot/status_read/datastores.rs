use std::path::Path;
use std::time::Duration;

use gobby_core::config::FalkorConfig;
use gobby_core::falkor::GraphClient;
use gobby_core::qdrant::healthz;
use reqwest::{Client, StatusCode, Url};
use serde::Serialize;
use serde_json::Value;

use super::Failure;

pub(crate) const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
const FINGERPRINT_TIMEOUT: Duration = Duration::from_millis(1500);
const FINGERPRINT_BODY_LIMIT: usize = 256 * 1024;

#[derive(Serialize)]
pub(super) struct Status {
    installed: bool,
    healthy: bool,
    url: Option<String>,
}

pub(super) async fn qdrant(home: &Path, url: Option<&str>) -> Status {
    let installed = home.join("services/docker-compose.yml").exists();
    let safe_url = url.and_then(public_http_url);
    let healthy = if installed && let Some(target) = url.map(str::to_owned) {
        tokio::task::spawn_blocking(move || healthz(&target, HEALTH_TIMEOUT))
            .await
            .is_ok_and(|result| result.is_ok_and(|status| status == StatusCode::OK))
    } else {
        false
    };
    Status {
        installed,
        healthy,
        url: safe_url,
    }
}

pub(super) async fn falkor(config: Option<FalkorConfig>) -> Result<Status, Failure> {
    let Some(config) = config else {
        return Ok(Status {
            installed: false,
            healthy: false,
            url: None,
        });
    };
    let url = redis_url(&config.host, config.port);
    tokio::task::spawn_blocking(move || {
        // EXISTS proves an authenticated round trip without creating a graph.
        GraphClient::from_config_with_timeouts(
            &config,
            "gobby-status-read",
            HEALTH_TIMEOUT,
            HEALTH_TIMEOUT,
        )
        .and_then(|mut client| client.graph_exists())
    })
    .await
    .map_err(|_| Failure::FalkorUnavailable)?
    .map_err(|_| Failure::FalkorUnavailable)?;
    Ok(Status {
        installed: true,
        healthy: true,
        url,
    })
}

pub(super) async fn embedding_provider(
    model: Option<&str>,
    api_base: Option<&str>,
    key: Option<&str>,
) -> Option<&'static str> {
    let has_key = key.is_some_and(|key| !key.trim().is_empty());
    match api_base {
        Some(base) if openai_cloud(base) => has_key.then_some("openai"),
        Some(base) => Some(fingerprint(base, key).await.unwrap_or("openai-compatible")),
        None if has_key && model.is_some_and(openai_model) => Some("openai"),
        None => None,
    }
}

fn openai_cloud(base: &str) -> bool {
    Url::parse(base).ok().is_some_and(|url| {
        url.host_str().is_some_and(|host| {
            host == "api.openai.com"
                || host.ends_with(".openai.azure.com")
                || host.ends_with(".services.ai.azure.com")
        })
    })
}

fn openai_model(model: &str) -> bool {
    let model = match model.split_once('/') {
        Some((prefix, model)) if prefix.eq_ignore_ascii_case("openai") => model,
        _ => model,
    };
    matches!(
        model,
        "text-embedding-3-small" | "text-embedding-3-large" | "text-embedding-ada-002"
    )
}

async fn fingerprint(base: &str, key: Option<&str>) -> Option<&'static str> {
    let base = Url::parse(&public_http_url(base)?).ok()?;
    let client = Client::builder()
        .timeout(FINGERPRINT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    for (path, provider) in [("/api/v1/models", "lmstudio"), ("/api/tags", "ollama")] {
        if request(&client, base.join(path).ok()?, key).await.is_some() {
            return Some(provider);
        }
    }
    let mut response = request(&client, base.join("/v1/models").ok()?, key).await?;
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if body.len() + chunk.len() > FINGERPRINT_BODY_LIMIT {
            return Some("openai-compatible");
        }
        body.extend_from_slice(&chunk);
    }
    let is_vllm = serde_json::from_slice::<Value>(&body)
        .ok()
        .is_some_and(|payload| {
            payload["data"]
                .as_array()
                .is_some_and(|models| models.iter().any(|model| model["owned_by"] == "vllm"))
        });
    Some(if is_vllm { "vllm" } else { "openai-compatible" })
}

async fn request(client: &Client, url: Url, key: Option<&str>) -> Option<reqwest::Response> {
    let mut request = client.get(url);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.ok()?;
    (response.status() == StatusCode::OK).then_some(response)
}

fn public_http_url(input: &str) -> Option<String> {
    let mut url = Url::parse(input).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let raw_has_root = input.split_once("://").is_some_and(|(_, tail)| {
        tail.split(['?', '#'])
            .next()
            .is_some_and(|authority| authority.ends_with('/'))
    });
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    let mut rendered = url.to_string();
    if url.path() == "/" && !raw_has_root {
        rendered.pop();
    }
    Some(rendered)
}

fn redis_url(host: &str, port: u16) -> Option<String> {
    let mut url = Url::parse("redis://localhost").ok()?;
    let host = if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    url.set_host(Some(&host)).ok()?;
    url.set_port(Some(port)).ok()?;
    Some(url.to_string())
}
