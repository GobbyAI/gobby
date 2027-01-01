use serde_json::Value;

use super::{
    HubSkill,
    support::{rows, skill, text},
};

fn skills(reply: &Value) -> &[Value] {
    rows(reply["data"].get("skills").unwrap_or(&reply["skills"]))
}

pub(super) fn search_rows(reply: &Value) -> Vec<HubSkill> {
    skills(reply)
        .iter()
        .map(|row| {
            let id = text(row, "id");
            let name = text(row, "name");
            skill(
                id.or(name).unwrap_or_default(),
                name.or(id).unwrap_or_default(),
                text(row, "description").unwrap_or_default(),
                text(row, "version"),
                row["stars"].as_f64().or_else(|| row["score"].as_f64()),
            )
        })
        .collect()
}

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use gobby_core::{domain_error::DomainError, route_family::BoxFut};
use percent_encoding::percent_decode_str;

use crate::sources::GitHubSource;

use super::{
    HubConfig, HubDownload, HubProvider,
    support::{FetchError, Http, Request, copy_github_skill, default_base, endpoint, unavailable},
};

const BASE: &str = "https://skillsmp.com/api/v1";
const MISSING_KEY: &str = "SkillsMP API key not configured. Missing key: SKILLSMP_API_KEY. Run 'gobby install' or 'gobby secrets set SKILLSMP_API_KEY <value>'.";

pub fn new(config: HubConfig) -> impl HubProvider {
    Client {
        config,
        http: Http::new(),
    }
}

struct Client {
    config: HubConfig,
    http: Http,
}

impl Client {
    async fn request(&self, query: &str, limit: i64) -> Result<Value, DomainError> {
        let bearer = self
            .config
            .auth_token
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| unavailable(MISSING_KEY))?;
        let base = default_base(self.config.base_url.as_deref(), BASE);
        let mut url = endpoint(base, "skills/search")?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("limit", &limit.to_string());
        let mut request = Request::get(url);
        request.accept = Some("application/json");
        request.bearer = Some(bearer);
        let reply = self
            .http
            .fetch(request)
            .await
            .map_err(|error| match error {
                FetchError::Request(message) => {
                    unavailable(format!("SkillsMP request failed: {message}"))
                }
                FetchError::TooLarge => unavailable("SkillsMP response exceeded its size limit"),
            })?;
        if !reply.status.is_success() {
            return Err(unavailable(format!(
                "SkillsMP API error: {}",
                reply.status.as_u16()
            )));
        }
        serde_json::from_slice(&reply.body)
            .map_err(|error| unavailable(format!("SkillsMP invalid response: {error}")))
    }

    async fn exact_skill(&self, slug: &str) -> Result<Value, DomainError> {
        for query in lookup_queries(slug) {
            let reply = self.request(&query, 10).await?;
            if let Some(row) = skills(&reply)
                .iter()
                .find(|row| text(row, "id") == Some(slug) || text(row, "slug") == Some(slug))
            {
                return Ok(row.clone());
            }
        }
        Err(unavailable(format!("Skill not found: {slug}")))
    }
}

impl HubProvider for Client {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: i64,
    ) -> BoxFut<'a, Result<Vec<HubSkill>, DomainError>> {
        Box::pin(async move {
            self.request(query, limit)
                .await
                .map(|reply| search_rows(&reply))
        })
    }

    fn download<'a>(
        &'a self,
        slug: &'a str,
        version: Option<&'a str>,
        target: &'a Path,
    ) -> BoxFut<'a, Result<HubDownload, DomainError>> {
        Box::pin(async move {
            let row = self.exact_skill(slug).await?;
            let url = text(&row, "githubUrl")
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| unavailable("No GitHub source URL provided"))?;
            let (source, relative) = github_source(url, version.filter(|value| !value.is_empty()))?;
            let resolved_version = source.reference().map(str::to_owned);
            copy_github_skill(source, relative.as_deref(), target).await?;
            Ok(HubDownload {
                slug: slug.to_owned(),
                path: target.to_path_buf(),
                version: resolved_version,
                provenance: None,
            })
        })
    }
}

pub(super) fn lookup_queries(slug: &str) -> Vec<String> {
    let base = slug.strip_suffix("-skill-md").unwrap_or(slug);
    let markers = ["-skills-", "-skill-", "-plugins-", "-library-"];
    let parts: Vec<_> = base.split('-').collect();
    let mut seen = HashSet::new();
    std::iter::once(slug.to_owned())
        .chain(markers.into_iter().filter_map(|marker| {
            base.rsplit_once(marker)
                .map(|(_, suffix)| suffix.to_owned())
        }))
        .chain([3, 2, 4, 5, 1, 6, 7, 8].into_iter().filter_map(|width| {
            parts
                .len()
                .checked_sub(width)
                .map(|start| parts[start..].join("-"))
        }))
        .filter(|query| !query.is_empty() && seen.insert(query.clone()))
        .collect()
}

pub(super) fn github_source(
    url: &str,
    version: Option<&str>,
) -> Result<(GitHubSource, Option<PathBuf>), DomainError> {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    if !matches!(scheme, "http" | "https") {
        return Err(unavailable(format!(
            "Unsupported GitHub URL scheme: {scheme}"
        )));
    }
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.contains('@') {
        return Err(unavailable(
            "GitHub source URL must not contain credentials",
        ));
    }
    let host = host.to_ascii_lowercase();
    if !matches!(host.as_str(), "github.com" | "raw.githubusercontent.com") {
        return Err(unavailable(format!("Unsupported GitHub source URL: {url}")));
    }
    let parts: Vec<_> = path
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| percent_decode_str(part).decode_utf8_lossy())
        .collect();
    let (branch, relative) = match (host.as_str(), parts.as_slice()) {
        ("raw.githubusercontent.com", [_, _, branch, tail @ ..]) if !tail.is_empty() => {
            (Some(branch.as_ref()), skill_parent(tail)?)
        }
        ("raw.githubusercontent.com", _) => {
            return Err(unavailable("Raw GitHub URL must point to SKILL.md"));
        }
        (_, [_, _]) => (None, None),
        (_, [_, _, kind, branch, tail @ ..]) if kind == "tree" => {
            (Some(branch.as_ref()), skill_directory(tail)?)
        }
        (_, [_, _, kind]) if kind == "tree" => {
            return Err(unavailable("GitHub tree URL must include a branch"));
        }
        (_, [_, _, kind, branch, tail @ ..]) if kind == "blob" && !tail.is_empty() => {
            (Some(branch.as_ref()), skill_parent(tail)?)
        }
        (_, [_, _, kind, ..]) if kind == "blob" => {
            return Err(unavailable("GitHub blob URL must point to SKILL.md"));
        }
        (_, [_, _, tail @ ..]) if tail.last().is_some_and(|leaf| leaf == "SKILL.md") => {
            (None, skill_parent(tail)?)
        }
        (_, [_, _, ..]) => return Err(unavailable("Unsupported GitHub source URL shape")),
        _ => return Err(unavailable("GitHub URL must include owner and repository")),
    };
    let owner = &parts[0];
    let repo = parts[1].strip_suffix(".git").unwrap_or(parts[1].as_ref());
    if owner.contains(['/', '#']) || repo.contains(['/', '#']) {
        return Err(unavailable("Invalid GitHub repository reference"));
    }
    let mut reference = format!("{owner}/{repo}");
    if let Some(branch) = version.or(branch) {
        if branch.contains('#') {
            return Err(unavailable("Invalid GitHub repository reference"));
        }
        reference.push('#');
        reference.push_str(branch);
    }
    let source = GitHubSource::parse(&reference).map_err(|error| unavailable(error.to_string()))?;
    Ok((source, relative))
}

fn skill_parent(parts: &[std::borrow::Cow<'_, str>]) -> Result<Option<PathBuf>, DomainError> {
    let Some((leaf, parent)) = parts.split_last() else {
        return Err(unavailable("GitHub source URL must point to SKILL.md"));
    };
    if leaf != "SKILL.md" {
        return Err(unavailable("GitHub source URL must point to SKILL.md"));
    }
    skill_directory(parent)
}

fn skill_directory(parts: &[std::borrow::Cow<'_, str>]) -> Result<Option<PathBuf>, DomainError> {
    if parts
        .iter()
        .any(|part| matches!(part.as_ref(), "" | "." | "..") || part.contains(['/', '\\']))
    {
        return Err(unavailable("GitHub source URL contains an unsafe path"));
    }
    Ok((!parts.is_empty()).then(|| parts.iter().map(|part| part.as_ref()).collect()))
}
