//! Collect bounded GitHub documentation for a non-mutating import preview.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use axum::http::{HeaderMap, HeaderValue, Method, header};
use gobby_ai::host::{HostRequest, HostResponse, HostTimeouts, TransportError};
use gobby_ai::llm::{TextGenerationRequest, TextGenerationService};
use gobby_core::postgres_pool::Pool;
use gobby_workflows::templates::{TemplateMode, Templates};
use serde_json::{Map, Value};
use tokio_rustls::rustls::ClientConfig;
use uuid::Uuid;

use crate::ai_transport::{AiHttpTransport, Destination, PeerScope, SystemResolver};

use super::{
    clean_github_context, github_repository, preview_for_project, valid_repository_component,
};

const API_ORIGIN: &str = "https://api.github.com";
const MAX_CANDIDATES: usize = 3;
const MAX_CONTEXT_CHARS: usize = 14_000;
const REQUEST_BUDGET: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Select GitHub documentation by a repository link or by repository search.
pub enum Source<'a> {
    Repository(&'a str),
    Search(&'a str),
}

/// Collect GitHub context without following redirects or dialing non-public peers.
pub async fn documentation(
    source: Source<'_>,
    token: Option<&HeaderValue>,
    tls: ClientConfig,
) -> Result<String> {
    let destination = Destination::new(API_ORIGIN, PeerScope::Public)
        .context("invalid configured GitHub API origin")?;
    let transport = Arc::new(AiHttpTransport::new(
        vec![destination],
        Arc::new(SystemResolver),
        tls,
        MAX_RESPONSE_BYTES,
    ));
    documentation_with(source, token, move |request| {
        let transport = Arc::clone(&transport);
        async move { transport.send(request).await }
    })
    .await
}

pub(super) async fn documentation_with<Fut>(
    source: Source<'_>,
    token: Option<&HeaderValue>,
    send: impl Fn(HostRequest) -> Fut + Sync,
) -> Result<String>
where
    Fut: std::future::Future<Output = Result<HostResponse, TransportError>> + Send,
{
    let context = match source {
        Source::Repository(url) => {
            let (owner, repo) = github_repository(url)?;
            let metadata = request(&send, &format!("/repos/{owner}/{repo}"), token, false).await?;
            let metadata =
                serde_json::from_slice(&metadata.body).context("invalid GitHub metadata")?;
            let readme = readme(&send, &owner, &repo, token).await;
            format_repository(&owner, &repo, metadata, readme)?
        }
        Source::Search(query) => search_context(&send, query, token).await?,
    };
    Ok(context.chars().take(MAX_CONTEXT_CHARS).collect())
}

/// Delimit repository documentation before sending it to a model.
pub fn render_prompt(
    source: &str,
    mut input: Map<String, Value>,
    documentation: &str,
) -> Result<String> {
    let renderer = Templates::new();
    let context = Map::from_iter([(
        "documentation".to_owned(),
        Value::String(documentation.to_owned()),
    )]);
    let delimited = renderer.render(
        TemplateMode::Prompt,
        "{{ documentation | untrusted }}",
        &context,
    )?;
    input.insert(
        "fetched_context".to_owned(),
        Value::String(delimited.clone()),
    );
    let prompt = renderer.render(TemplateMode::Prompt, source, &input)?;
    Ok(format!(
        "{prompt}\n\nFetched documentation context:\n{delimited}\n\nUse only the fetched documentation above. Return the requested JSON object."
    ))
}

/// Generate a preview from delimited documentation for an admitted project.
/// Applying it requires an authenticated add request and fresh add validation.
pub async fn generate_preview(
    model: &TextGenerationService,
    mut request: TextGenerationRequest,
    pool: &Pool,
    project: Uuid,
    source: &str,
    input: Map<String, Value>,
    documentation: &str,
) -> Result<Value> {
    request.prompt = render_prompt(source, input, documentation)?;
    let result = model
        .generate_result(request)
        .await
        .map_err(|_| anyhow!("could not generate MCP import preview"))?;
    let config = extract_config(&result.text)?;
    preview_for_project(pool, project, config).await
}

fn extract_config(text: &str) -> Result<Value> {
    let text = text.trim();
    let content = text
        .split("```")
        .skip(1)
        .step_by(2)
        .map(|block| block.trim().strip_prefix("json").unwrap_or(block).trim());
    std::iter::once(text)
        .chain(content)
        .find_map(|candidate| {
            let config: Value = serde_json::from_str(candidate).ok()?;
            config.is_object().then_some(config)
        })
        .context("could not extract valid MCP configuration from documentation")
}

async fn search_context<Fut>(
    send: &(impl Fn(HostRequest) -> Fut + Sync),
    query: &str,
    token: Option<&HeaderValue>,
) -> Result<String>
where
    Fut: std::future::Future<Output = Result<HostResponse, TransportError>> + Send,
{
    let normalized = query.to_lowercase();
    let mut terms = query.trim().to_owned();
    if !normalized.contains("mcp") {
        terms.push_str(" mcp");
    }
    if !normalized.contains("server") {
        terms.push_str(" server");
    }
    let params = form_urlencoded::Serializer::new(String::new())
        .append_pair("q", terms.trim())
        .append_pair("sort", "stars")
        .append_pair("order", "desc")
        .append_pair("per_page", "3")
        .finish();
    let body = request(
        send,
        &format!("/search/repositories?{params}"),
        token,
        false,
    )
    .await?
    .body;
    let result = serde_json::from_slice(&body).context("invalid GitHub search response")?;
    let (result, _) = clean_github_context(result, String::new())?;
    let mut sections = vec![format!("GitHub repository search query: {query}")];
    if let Some(items) = result.get("items").and_then(Value::as_array) {
        for item in items.iter().take(MAX_CANDIDATES) {
            let full_name = text(item, "full_name");
            let Some((owner, repo)) = full_name.split_once('/') else {
                continue;
            };
            if !valid_repository_component(owner) || !valid_repository_component(repo) {
                continue;
            }
            let readme = readme(send, owner, repo, token).await;
            sections.push(format_repository(owner, repo, item.clone(), readme)?);
        }
    }
    if sections.len() == 1 {
        return Ok(format!("No GitHub repositories found for query: {query}"));
    }
    Ok(sections.join("\n\n"))
}

async fn readme<Fut>(
    send: &(impl Fn(HostRequest) -> Fut + Sync),
    owner: &str,
    repo: &str,
    token: Option<&HeaderValue>,
) -> String
where
    Fut: std::future::Future<Output = Result<HostResponse, TransportError>> + Send,
{
    match request(send, &format!("/repos/{owner}/{repo}/readme"), token, true).await {
        Ok(response) => String::from_utf8_lossy(&response.body).into_owned(),
        Err(_) => "README unavailable".to_owned(),
    }
}

fn format_repository(owner: &str, repo: &str, metadata: Value, readme: String) -> Result<String> {
    let (metadata, readme) = clean_github_context(metadata, readme)?;
    let description = text(&metadata, "description");
    let branch = text(&metadata, "default_branch");
    let language = text(&metadata, "language");
    let stars = metadata
        .get("stargazers_count")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    Ok(format!(
        "GitHub repository: {owner}/{repo}\nURL: https://github.com/{owner}/{repo}\nDescription: {description}\nDefault branch: {branch}\nPrimary language: {language}\nStars: {stars}\n\nREADME:\n{readme}"
    ))
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

async fn request<Fut>(
    send: &(impl Fn(HostRequest) -> Fut + Sync),
    path: &str,
    token: Option<&HeaderValue>,
    raw: bool,
) -> Result<HostResponse>
where
    Fut: std::future::Future<Output = Result<HostResponse, TransportError>> + Send,
{
    let accept = if raw {
        "application/vnd.github.raw+json"
    } else {
        "application/vnd.github+json"
    };
    let mut headers = HeaderMap::from_iter([
        (header::USER_AGENT, HeaderValue::from_static("gobby")),
        (header::ACCEPT, HeaderValue::from_static(accept)),
    ]);
    if let Some(token) = token {
        let mut authorization = token.clone();
        authorization.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, authorization);
    }
    let response = tokio::time::timeout(
        REQUEST_BUDGET,
        send(HostRequest {
            method: Method::GET,
            url: format!("{API_ORIGIN}{path}"),
            headers,
            body: Default::default(),
            timeouts: HostTimeouts {
                connect: REQUEST_BUDGET,
                read: REQUEST_BUDGET,
            },
        }),
    )
    .await
    .context("GitHub import request timed out")?
    .map_err(|error| match error {
        TransportError::Timeout => anyhow!("GitHub import request timed out"),
        _ => anyhow!("GitHub import request failed"),
    })?;
    ensure!(
        response.status.is_success(),
        "GitHub import API returned HTTP {}",
        response.status
    );
    ensure!(
        response.body.len() <= MAX_RESPONSE_BYTES,
        "GitHub import response exceeds size limit"
    );
    Ok(response)
}
