use std::{
    io,
    path::{Component, Path},
    sync::{Arc, OnceLock},
    time::Duration,
};

use gobby_core::{
    domain_error::{DomainError, DomainErrorClass},
    invisible_unicode::strip_invisible_unicode,
    route_family::BoxFut,
};
use reqwest::{Client, Method, StatusCode, Url, header};
use serde_json::Value;
use tokio::{fs, io::AsyncWriteExt};

use super::HubSkill;

const MAX_JSON_BYTES: usize = 10 * 1024 * 1024;
const USER_AGENT: &str = concat!("gobby/", env!("CARGO_PKG_VERSION"));

pub(super) fn unavailable(message: impl Into<String>) -> DomainError {
    DomainError::new(DomainErrorClass::Unavailable, message)
}

pub(super) fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}

pub(super) fn capacity(message: impl Into<String>) -> DomainError {
    DomainError::new(DomainErrorClass::Capacity, message)
}

pub(super) fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub(super) fn text<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

pub(super) fn skill(
    slug: &str,
    display_name: &str,
    description: &str,
    version: Option<&str>,
    score: Option<f64>,
) -> HubSkill {
    HubSkill {
        slug: strip_invisible_unicode(slug).0,
        display_name: strip_invisible_unicode(display_name).0,
        description: strip_invisible_unicode(description).0,
        version: version.map(|value| strip_invisible_unicode(value).0),
        score,
    }
}

pub(super) fn endpoint(base: &str, suffix: &str) -> Result<Url, DomainError> {
    Url::parse(&format!("{}/{suffix}", base.trim_end_matches('/')))
        .map_err(|_| unavailable("Invalid hub URL"))
}

pub(super) fn default_base<'a>(configured: Option<&'a str>, default: &'static str) -> &'a str {
    configured
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
}

pub(super) struct Request<'a> {
    pub url: Url,
    pub method: Method,
    pub accept: Option<&'a str>,
    pub bearer: Option<&'a str>,
    pub timeout: Duration,
    pub limit: usize,
}

impl Request<'_> {
    pub fn get(url: Url) -> Self {
        Self {
            url,
            method: Method::GET,
            accept: None,
            bearer: None,
            timeout: Duration::from_secs(30),
            limit: MAX_JSON_BYTES,
        }
    }
}

pub(super) struct Reply {
    pub status: StatusCode,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub(super) enum FetchError {
    Request(String),
    TooLarge,
}

pub(super) struct Http(Arc<dyn Transport>);

pub(super) trait Transport: Send + Sync {
    fn fetch<'a>(&'a self, request: Request<'a>) -> BoxFut<'a, Result<Reply, FetchError>>;
}

impl Http {
    pub fn new() -> Self {
        Self(Arc::new(LiveHttp::default()))
    }

    pub async fn fetch(&self, request: Request<'_>) -> Result<Reply, FetchError> {
        if !request.url.username().is_empty() || request.url.password().is_some() {
            return Err(FetchError::Request(
                "Hub URL must not contain credentials".into(),
            ));
        }
        self.0.fetch(request).await
    }

    #[cfg(test)]
    pub fn recorded(transport: impl Transport + 'static) -> Self {
        Self(Arc::new(transport))
    }
}

#[derive(Default)]
struct LiveHttp(OnceLock<Result<Client, String>>);

impl Transport for LiveHttp {
    fn fetch<'a>(&'a self, request: Request<'a>) -> BoxFut<'a, Result<Reply, FetchError>> {
        Box::pin(async move {
            let client = self.0.get_or_init(|| {
                Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .user_agent(USER_AGENT)
                    .build()
                    .map_err(|error| error.without_url().to_string())
            });
            let client = client
                .as_ref()
                .map_err(|error| FetchError::Request(error.clone()))?;
            let mut outgoing = client
                .request(request.method, request.url)
                .timeout(request.timeout);
            if let Some(accept) = request.accept {
                outgoing = outgoing.header(header::ACCEPT, accept);
            }
            if let Some(token) = request.bearer.filter(|value| !value.is_empty()) {
                outgoing = outgoing.bearer_auth(token);
            }
            let mut response = outgoing.send().await.map_err(request_error)?;
            let status = response.status();
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let mut body = Vec::new();
            if status.is_success() {
                if response
                    .content_length()
                    .is_some_and(|size| size > request.limit as u64)
                {
                    return Err(FetchError::TooLarge);
                }
                while let Some(chunk) = response.chunk().await.map_err(request_error)? {
                    if chunk.len() > request.limit.saturating_sub(body.len()) {
                        return Err(FetchError::TooLarge);
                    }
                    body.extend_from_slice(&chunk);
                }
            }
            Ok(Reply {
                status,
                location,
                body,
            })
        })
    }
}

fn request_error(error: reqwest::Error) -> FetchError {
    FetchError::Request(error.without_url().to_string())
}

pub(super) async fn write_payload(root: &Path, relative: &Path, data: &[u8]) -> io::Result<()> {
    let mut destination = root.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(part) = part else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid skill path",
            ));
        };
        destination.push(part);
        if parts.peek().is_some() {
            match fs::create_dir(&destination).await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if !fs::symlink_metadata(&destination).await?.is_dir() {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .await?;
    file.write_all(data).await?;
    file.flush().await
}

/// Slice an ordered local result the same way as Python's [:limit].
pub(super) fn truncate<T>(results: &mut Vec<T>, limit: i64) {
    let length = i64::try_from(results.len()).unwrap_or(i64::MAX);
    let end = if limit < 0 {
        length.saturating_add(limit).max(0)
    } else {
        limit
    };
    results.truncate(usize::try_from(end).unwrap_or(usize::MAX));
}

pub(super) async fn copy_github_skill(
    source: crate::sources::GitHubSource,
    relative: Option<&Path>,
    target: &Path,
) -> Result<(), DomainError> {
    if relative.is_some_and(|path| {
        path.components()
            .any(|part| !matches!(part, Component::Normal(_)))
    }) {
        return Err(unavailable("GitHub source URL contains an unsafe path"));
    }
    let (stage, checkout) = tokio::task::spawn_blocking(move || {
        let stage = tempfile::tempdir().map_err(copy_error)?;
        let directory = stage.path().join("checkout");
        crate::sources::github_checkout(&directory, &source, crate::sources::CHECKOUT_DEADLINE)?;
        Ok::<_, DomainError>((stage, directory))
    })
    .await
    .map_err(copy_error)??;
    let directory = relative.map_or_else(|| checkout.clone(), |path| checkout.join(path));
    copy_tree(&checkout, &directory, target).await?;
    drop(stage);
    Ok(())
}

pub(super) async fn copy_tree(
    checkout: &Path,
    source: &Path,
    target: &Path,
) -> Result<(), DomainError> {
    let checkout = fs::canonicalize(checkout).await.map_err(copy_error)?;
    let source = resolve_checkout_path(&checkout, source).await?;
    if !fs::metadata(&source).await.map_err(copy_error)?.is_dir() {
        return Err(unavailable(format!(
            "Skill path is not a directory: {}",
            source.display()
        )));
    }
    let document = source.join("SKILL.md");
    if fs::symlink_metadata(&document).await.is_err() {
        return Err(unavailable(format!(
            "SKILL.md not found in GitHub source: {}",
            source.display()
        )));
    }
    let document = resolve_checkout_path(&checkout, &document).await?;
    if !fs::metadata(document).await.map_err(copy_error)?.is_file() {
        return Err(unavailable(format!(
            "SKILL.md not found in GitHub source: {}",
            source.display()
        )));
    }
    let mut pending = vec![(vec![source], target.to_path_buf())];
    while let Some((ancestors, output)) = pending.pop() {
        let Some(directory) = ancestors.last() else {
            continue;
        };
        let mut entries = fs::read_dir(directory).await.map_err(copy_error)?;
        while let Some(entry) = entries.next_entry().await.map_err(copy_error)? {
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let destination = output.join(name);
            let kind = entry.file_type().await.map_err(copy_error)?;
            let path = if kind.is_symlink() {
                resolve_checkout_path(&checkout, &entry.path()).await?
            } else {
                entry.path()
            };
            let kind = fs::metadata(&path).await.map_err(copy_error)?.file_type();
            if kind.is_dir() {
                if ancestors.contains(&path) {
                    return Err(unavailable("GitHub skill contains a directory link cycle"));
                }
                fs::create_dir(&destination).await.map_err(copy_error)?;
                let mut next = ancestors.clone();
                next.push(path);
                pending.push((next, destination));
            } else if kind.is_file() {
                fs::copy(path, destination).await.map_err(copy_error)?;
            } else {
                return Err(unavailable(
                    "GitHub skill contains an unsupported file type",
                ));
            }
        }
    }
    Ok(())
}

async fn resolve_checkout_path(
    checkout: &Path,
    path: &Path,
) -> Result<std::path::PathBuf, DomainError> {
    let canonical = fs::canonicalize(path).await.map_err(copy_error)?;
    let relative = canonical
        .strip_prefix(checkout)
        .map_err(|_| unavailable("GitHub skill link leaves the checkout"))?;
    if relative.components().any(|part| part.as_os_str() == ".git") {
        return Err(unavailable(
            "GitHub skill link targets repository bookkeeping",
        ));
    }
    Ok(canonical)
}

fn copy_error(error: impl std::fmt::Display) -> DomainError {
    unavailable(error.to_string())
}
