use serde_json::Value;

use super::support::{rows, text};

pub(super) fn directories(reply: &Value) -> impl Iterator<Item = (&str, bool)> {
    rows(reply).iter().filter_map(|entry| {
        if text(entry, "type") != Some("dir") {
            return None;
        }
        let name = text(entry, "name").unwrap_or_default();
        let has_url = text(entry, "url").is_some_and(|url| !url.is_empty());
        (!name.starts_with('.')).then_some((name, has_url))
    })
}

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use gobby_core::{domain_error::DomainError, route_family::BoxFut};
use reqwest::{Method, StatusCode, Url};

use crate::sources::GitHubSource;

use super::{
    HubConfig, HubDownload, HubProvider, HubSkill,
    support::{
        FetchError, Http, Reply, Request, capacity, copy_github_skill, skill, truncate, unavailable,
    },
};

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

    fn branch(&self) -> &str {
        self.config.branch.as_deref().unwrap_or("main")
    }

    fn repo(&self) -> &str {
        self.config.repo.as_deref().unwrap_or_default()
    }

    fn path(&self) -> &str {
        self.config
            .path
            .as_deref()
            .unwrap_or_default()
            .trim_matches('/')
    }

    fn contents_url(&self, tail: &[&str]) -> Option<Url> {
        let repo = GitHubSource::parse(self.repo()).ok()?;
        let mut url = Url::parse("https://api.github.com").ok()?;
        url.path_segments_mut()
            .ok()?
            .extend(["repos", repo.owner(), repo.repository(), "contents"])
            .extend(self.path().split('/').filter(|part| !part.is_empty()))
            .extend(tail);
        if !self.branch().is_empty() {
            url.query_pairs_mut().append_pair("ref", self.branch());
        }
        Some(url)
    }

    async fn contents(&self, method: Method, tail: &[&str]) -> Result<Option<Reply>, DomainError> {
        let Some(url) = self.contents_url(tail) else {
            return Ok(None);
        };
        let mut request = Request::get(url);
        request.accept = Some("application/vnd.github.v3+json");
        request.bearer = self.config.auth_token.as_deref();
        if method == Method::HEAD {
            request.timeout = Duration::from_secs(10);
        }
        request.method = method;
        match self.http.fetch(request).await {
            Ok(reply) => Ok(Some(reply)),
            Err(FetchError::TooLarge) => {
                Err(capacity("GitHub contents response exceeds size limit"))
            }
            Err(FetchError::Request(_)) => Ok(None),
        }
    }

    async fn listed_directories(&self, tail: &[&str]) -> Result<Option<Value>, DomainError> {
        let Some(reply) = self.contents(Method::GET, tail).await? else {
            return Ok(None);
        };
        if !reply.status.is_success() {
            return Ok(None);
        }
        Ok(serde_json::from_slice(&reply.body).ok())
    }

    async fn list(&self) -> Result<Vec<HubSkill>, DomainError> {
        let Some(root) = self.listed_directories(&[]).await? else {
            return Ok(Vec::new());
        };
        let mut entries = directories(&root).peekable();
        if let Some(&(first, true)) = entries.peek() {
            let direct = self.contents(Method::HEAD, &[first, "SKILL.md"]).await?;
            if !direct.is_some_and(|reply| reply.status == StatusCode::OK) {
                let mut nested = Vec::new();
                for (category, _) in entries {
                    if let Some(children) = self.listed_directories(&[category]).await? {
                        nested.extend(directories(&children).map(|(name, _)| {
                            skill(&format!("{category}/{name}"), name, "", None, None)
                        }));
                    }
                }
                return Ok(nested);
            }
        }
        Ok(entries
            .map(|(name, _)| skill(name, name, "", None, None))
            .collect())
    }
}

impl HubProvider for Client {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: i64,
    ) -> BoxFut<'a, Result<Vec<HubSkill>, DomainError>> {
        Box::pin(async move {
            let needle = query.to_lowercase();
            let mut results = self.list().await?;
            results.truncate(1000);
            results.retain(|row| {
                row.slug.to_lowercase().contains(&needle)
                    || row.display_name.to_lowercase().contains(&needle)
            });
            truncate(&mut results, limit);
            Ok(results)
        })
    }

    fn download<'a>(
        &'a self,
        slug: &'a str,
        version: Option<&'a str>,
        target: &'a Path,
    ) -> BoxFut<'a, Result<HubDownload, DomainError>> {
        Box::pin(async move {
            let repo = self.repo();
            if !repo.contains('/') {
                return Err(unavailable(format!(
                    "Invalid repo format: {repo}, expected owner/repo"
                )));
            }
            let version = version
                .filter(|value| !value.is_empty())
                .unwrap_or(self.branch());
            let remote = if version.is_empty() {
                repo.to_owned()
            } else {
                format!("{repo}#{version}")
            };
            let source =
                GitHubSource::parse(&remote).map_err(|error| unavailable(error.to_string()))?;
            let mut relative = PathBuf::from(self.path());
            let slug_path = Path::new(slug);
            if slug_path.is_absolute() {
                return Err(unavailable("GitHub source URL contains an unsafe path"));
            }
            relative.push(slug_path);
            copy_github_skill(source, Some(&relative), target).await?;
            Ok(HubDownload {
                slug: slug.to_owned(),
                path: target.to_path_buf(),
                version: Some(version.to_owned()),
                provenance: None,
            })
        })
    }
}
