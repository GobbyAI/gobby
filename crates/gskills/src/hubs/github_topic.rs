pub(super) fn item_id(item: &str) -> Result<String, &'static str> {
    let (repo, path) = item.split_once(':').ok_or("invalid GitHub topic item ID")?;
    if path.contains(':') {
        return Err("invalid GitHub topic item ID");
    }
    let (owner, name) = repo
        .split_once('/')
        .ok_or("invalid GitHub topic repository")?;
    if !owner
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || owner.len() > 39
        || !owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return Err("invalid GitHub topic repository");
    }
    if path.contains('\\')
        || path.bytes().any(|byte| byte < 32 || byte == 127)
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("invalid GitHub topic path");
    }
    Ok(item.to_owned())
}

use std::{path::Path, sync::Arc, time::Duration};

use futures_util::{StreamExt, stream};
use gobby_core::{
    casefold::casefold,
    domain_error::{DomainError, DomainErrorClass},
    route_family::BoxFut,
};
use reqwest::{StatusCode, Url};
use serde_json::Value;
use tokio::sync::Mutex;

use super::{
    HubConfig, HubDownload, HubProvider, HubSkill,
    support::{
        FetchError, Http, Reply, Request, capacity, default_base, endpoint, rows, skill, text,
        truncate, unavailable, write_payload,
    },
};

const BASE: &str = "https://api.github.com";
const MAX_REPOS: usize = 100;
const MAX_SEARCH_PAGES: usize = 3;
const MAX_CONCURRENT_PROBES: usize = 4;
const MAX_TREE_ENTRIES: usize = 200;
const MAX_TREE_DEPTH: usize = 3;
const MAX_SKILLS_PER_REPO: usize = 50;
const MAX_SKILL_BYTES: i64 = 256 * 1024;
const MAX_ARCHIVE_BYTES: usize = 10 * 1024 * 1024;
const MAX_ARCHIVE_REDIRECTS: usize = 20;

pub fn new(config: HubConfig) -> impl HubProvider {
    Client::with_http(config, Http::new())
}

pub(super) struct Client {
    config: HubConfig,
    http: Http,
    records: Mutex<Arc<[Record]>>,
}

#[derive(Clone)]
struct Record {
    id: String,
    repo: String,
    path: String,
    sha: String,
}

struct Candidate {
    repo: String,
    branch: String,
}

impl Client {
    pub(super) fn with_http(config: HubConfig, http: Http) -> Self {
        Self {
            config,
            http,
            records: Mutex::new(Arc::new([])),
        }
    }

    fn url(&self, suffix: &str) -> Result<Url, DomainError> {
        endpoint(default_base(self.config.base_url.as_deref(), BASE), suffix)
    }

    async fn get(&self, url: Url) -> Result<Reply, DomainError> {
        let mut request = Request::get(url);
        request.accept = Some("application/vnd.github+json");
        request.bearer = self.config.auth_token.as_deref();
        self.http.fetch(request).await.map_err(|error| {
            fetch_error(
                error,
                capacity("GitHub topic API response exceeds size limit"),
            )
        })
    }

    async fn page(&self, page: usize) -> Result<Vec<Candidate>, DomainError> {
        let mut url = self.url("search/repositories")?;
        url.query_pairs_mut()
            .append_pair("q", &format!("topic:{}", self.config.topic))
            .append_pair("per_page", "100")
            .append_pair("page", &page.to_string());
        for retry in 0..2 {
            let reply = self.get(url.clone()).await?;
            if reply.status != StatusCode::FORBIDDEN {
                return candidates(reply);
            }
            tokio::time::sleep(Duration::from_secs(1 << retry)).await;
        }
        let reply = self.get(url).await?;
        if reply.status == StatusCode::FORBIDDEN {
            return Err(unavailable("GitHub topic discovery rate limited"));
        }
        candidates(reply)
    }

    async fn probe(&self, candidate: Candidate) -> Result<Vec<Record>, DomainError> {
        item_id(&format!("{}:skills", candidate.repo)).map_err(unavailable)?;
        let mut commit_url = self.url(&format!("repos/{}/commits", candidate.repo))?;
        commit_url
            .path_segments_mut()
            .map_err(|_| unavailable("Invalid hub URL"))?
            .push(&candidate.branch);
        let commit = response_json(self.get(commit_url).await?)?;
        let sha = text(&commit, "sha")
            .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| unavailable("repository returned invalid commit SHA"))?;
        let mut tree_url = self.url(&format!("repos/{}/git/trees/{sha}", candidate.repo))?;
        tree_url.query_pairs_mut().append_pair("recursive", "1");
        let tree = response_json(self.get(tree_url).await?)?;
        let entries = rows(&tree["tree"]);
        if tree["truncated"].as_bool() == Some(true) || entries.len() > MAX_TREE_ENTRIES {
            return Ok(Vec::new());
        }
        let mut records = Vec::new();
        for entry in entries {
            if text(entry, "type") != Some("blob")
                || entry["size"]
                    .as_i64()
                    .is_none_or(|size| size > MAX_SKILL_BYTES)
            {
                continue;
            }
            let Some(path) = text(entry, "path").and_then(|path| path.strip_suffix("/SKILL.md"))
            else {
                continue;
            };
            if path
                .split('/')
                .filter(|part| !part.is_empty() && *part != ".")
                .count()
                > MAX_TREE_DEPTH
            {
                continue;
            }
            let id = item_id(&format!("{}:{path}", candidate.repo)).map_err(unavailable)?;
            records.push(Record {
                id,
                repo: candidate.repo.clone(),
                path: path.to_owned(),
                sha: sha.to_ascii_lowercase(),
            });
            if records.len() > MAX_SKILLS_PER_REPO {
                return Ok(Vec::new());
            }
        }
        Ok(records)
    }

    async fn discovered(&self) -> Result<Arc<[Record]>, DomainError> {
        let mut saved = self.records.lock().await;
        if !saved.is_empty() {
            return Ok(Arc::clone(&saved));
        }
        let mut candidates = Vec::new();
        for page in 1..=MAX_SEARCH_PAGES {
            let batch = self.page(page).await?;
            let last = batch.len() < MAX_REPOS;
            candidates.extend(batch.into_iter().take(MAX_REPOS - candidates.len()));
            if last || candidates.len() == MAX_REPOS {
                break;
            }
        }
        let batches = stream::iter(candidates)
            .map(|candidate| self.probe(candidate))
            .buffered(MAX_CONCURRENT_PROBES);
        futures_util::pin_mut!(batches);
        let mut records: Vec<Record> = Vec::new();
        let mut indexes = std::collections::HashMap::new();
        while let Some(batch) = batches.next().await {
            let batch = match batch {
                Ok(batch) => batch,
                Err(error) if error.class() == DomainErrorClass::Capacity => return Err(error),
                Err(_) => continue,
            };
            for record in batch {
                match indexes.entry(record.id.clone()) {
                    std::collections::hash_map::Entry::Occupied(index) => {
                        records[*index.get()] = record
                    }
                    std::collections::hash_map::Entry::Vacant(index) => {
                        index.insert(records.len());
                        records.push(record);
                    }
                }
            }
        }
        *saved = records.into();
        Ok(Arc::clone(&saved))
    }

    async fn archive(&self, record: &Record) -> Result<Vec<u8>, DomainError> {
        let mut url = self.url(&format!("repos/{}/tarball/{}", record.repo, record.sha))?;
        let mut bearer = self.config.auth_token.as_deref();
        for count in 0..=MAX_ARCHIVE_REDIRECTS {
            let mut request = Request::get(url.clone());
            request.accept = Some("application/vnd.github+json");
            request.bearer = bearer;
            request.limit = MAX_ARCHIVE_BYTES;
            let reply = self.http.fetch(request).await.map_err(|error| {
                fetch_error(error, unavailable("compressed archive cap exceeded"))
            })?;
            match reply.status.as_u16() {
                301 | 302 | 303 | 307 | 308 => {
                    if count == MAX_ARCHIVE_REDIRECTS {
                        break;
                    }
                    let location = reply
                        .location
                        .ok_or_else(|| unavailable("GitHub archive redirect has no location"))?;
                    let next = url
                        .join(&location)
                        .map_err(|_| unavailable("Invalid GitHub archive redirect"))?;
                    if !matches!(next.scheme(), "http" | "https")
                        || !next.username().is_empty()
                        || next.password().is_some()
                    {
                        return Err(unavailable("Invalid GitHub archive redirect"));
                    }
                    if next.origin() != url.origin() {
                        bearer = None;
                    }
                    url = next;
                }
                404 => return Err(unavailable("item_unavailable")),
                _ if reply.status.is_success() => return Ok(reply.body),
                status => {
                    return Err(unavailable(format!(
                        "GitHub topic download failed: HTTP {status}"
                    )));
                }
            }
        }
        Err(unavailable("Exceeded maximum allowed redirects"))
    }
}

impl HubProvider for Client {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: i64,
    ) -> BoxFut<'a, Result<Vec<HubSkill>, DomainError>> {
        Box::pin(async move {
            let records = self.discovered().await?;
            let needle = casefold(query);
            let mut results = Vec::new();
            for record in records.iter() {
                let name = record.path.rsplit('/').next().unwrap_or(&record.path);
                if casefold(&record.id).contains(&needle) || casefold(name).contains(&needle) {
                    results.push(skill(&record.id, name, "", Some(&record.sha), None));
                }
            }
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
            let records = self.discovered().await?;
            let slug = item_id(slug).map_err(|_| unavailable("item_unavailable"))?;
            let record = records
                .iter()
                .find(|record| {
                    record.id == slug && version.is_none_or(|version| version == record.sha)
                })
                .ok_or_else(|| unavailable("item_unavailable"))?;
            let compressed = self.archive(record).await?;
            let path = record.path.clone();
            let files = tokio::task::spawn_blocking(move || {
                crate::archive::read_topic_tar(&compressed, &path)
            })
            .await
            .map_err(|error| unavailable(error.to_string()))?
            .map_err(|error| unavailable(error.to_string()))?;
            for (relative, bytes) in files {
                write_payload(target, Path::new(&relative), &bytes)
                    .await
                    .map_err(|error| unavailable(error.to_string()))?;
            }
            Ok(HubDownload {
                slug: record.id.clone(),
                path: target.to_path_buf(),
                version: Some(record.sha.clone()),
                provenance: Some(
                    [
                        ("item_id".into(), record.id.clone()),
                        ("repo".into(), record.repo.clone()),
                        ("path".into(), record.path.clone()),
                        ("sha".into(), record.sha.clone()),
                    ]
                    .into_iter()
                    .collect(),
                ),
            })
        })
    }
}

fn response_json(reply: Reply) -> Result<Value, DomainError> {
    if !reply.status.is_success() {
        return Err(unavailable(format!(
            "GitHub topic API error: {}",
            reply.status.as_u16()
        )));
    }
    serde_json::from_slice(&reply.body).map_err(|error| unavailable(error.to_string()))
}

fn candidates(reply: Reply) -> Result<Vec<Candidate>, DomainError> {
    let value = response_json(reply)?;
    Ok(rows(&value["items"])
        .iter()
        .filter_map(|item| {
            Some(Candidate {
                repo: text(item, "full_name")?.to_owned(),
                branch: text(item, "default_branch")?.to_owned(),
            })
        })
        .collect())
}

fn fetch_error(error: FetchError, size_error: DomainError) -> DomainError {
    match error {
        FetchError::Request(message) => unavailable(message),
        FetchError::TooLarge => size_error,
    }
}
