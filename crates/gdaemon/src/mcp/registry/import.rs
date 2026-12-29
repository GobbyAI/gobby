//! Staging and validation for external MCP imports.

pub mod github;

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail, ensure};
use axum::http::Uri;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_templates::sync::mcp_templates::has_unprotected_credential;
use gobby_workflows::templates::{InvisibleCounts, clean_untrusted_value};
use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{SERVER_COLUMNS, decode_server, lifecycle, write};

/// Outcomes of copying explicitly selected server definitions between projects.
#[derive(Default)]
pub struct ProjectImport {
    pub imported: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub(crate) effects: Vec<(Uuid, lifecycle::LifecycleEffect)>,
}

#[derive(Debug)]
pub(crate) enum ProjectSelectionError {
    Empty,
    NoMatch,
}

impl std::fmt::Display for ProjectSelectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "no MCP servers found in source project",
            Self::NoMatch => "none of the requested MCP servers were found in source project",
        })
    }
}

impl std::error::Error for ProjectSelectionError {}

/// Copy config from an admitted source project to an admitted destination.
pub async fn import_from_project(
    transaction: &Transaction<'_>,
    source: Uuid,
    destination: Uuid,
    names: &[String],
) -> Result<ProjectImport> {
    let source_rows = transaction
        .query(
            &format!(
                "SELECT {SERVER_COLUMNS} FROM mcp_servers WHERE project_id = $1 ORDER BY name"
            ),
            &[&source],
        )
        .await
        .context("read MCP servers from the admitted source project")?;
    if source_rows.is_empty() {
        return Err(ProjectSelectionError::Empty.into());
    }
    let names: HashSet<_> = names.iter().map(|name| name.to_lowercase()).collect();
    let mut destination_names: HashSet<String> = transaction
        .query(
            "SELECT name FROM mcp_servers WHERE project_id = $1",
            &[&destination],
        )
        .await
        .context("read existing MCP server names in the destination project")?
        .into_iter()
        .map(|row| row.get::<_, String>(0).to_lowercase())
        .collect();

    let mut report = ProjectImport::default();
    for row in source_rows {
        let mut server = decode_server(row)?;
        let name = server.name.to_lowercase();
        if !names.is_empty() && !names.contains(&name) {
            continue;
        }
        if destination_names.contains(&name) {
            report.skipped.push(server.name);
            continue;
        }
        if !copyable_mapping(server.env.as_ref()) || !copyable_mapping(server.headers.as_ref()) {
            report.failed.push((
                server.name,
                "stored MCP credentials must use secret references before project import"
                    .to_owned(),
            ));
            continue;
        }
        if let Some(refusal) = write::reserved_refusal(&server) {
            report.failed.push((server.name, refusal));
            continue;
        }
        server.id = Uuid::new_v4();
        server.project_id = destination;
        server.template_id = None;
        server.template_values = None;
        server.runtime_hook = None;
        server.requires_oauth = false;
        server.oauth_provider = None;
        server.connect_timeout = Some(30.0);
        if let Err(error) = write::validated_url(&server) {
            report.failed.push((server.name, error.to_string()));
            continue;
        }
        if write::create(transaction, &server).await? {
            let effect = lifecycle::effect(None, Some(&server));
            if effect != lifecycle::LifecycleEffect::None {
                report.effects.push((server.id, effect));
            }
            destination_names.insert(name);
            report.imported.push(server.name);
        } else {
            report.skipped.push(server.name);
        }
    }
    if report.imported.is_empty() && report.skipped.is_empty() && report.failed.is_empty() {
        return Err(ProjectSelectionError::NoMatch.into());
    }
    Ok(report)
}

fn copyable_mapping(value: Option<&Value>) -> bool {
    value.is_none_or(|value| {
        value.is_null()
            || value.as_object().is_some_and(|fields| {
                fields.iter().all(|(key, value)| {
                    value
                        .as_str()
                        .is_some_and(|value| !has_unprotected_credential(key, value))
                })
            })
    })
}

/// Identify the GitHub repository before building a GitHub API request.
pub fn github_repository(url: &str) -> Result<(String, String)> {
    let url = url.trim();
    let url = if url.starts_with("github.com/") {
        Cow::Owned(format!("https://{url}"))
    } else if url.starts_with("//") {
        Cow::Owned(format!("https:{url}"))
    } else {
        Cow::Borrowed(url)
    };
    let uri: Uri = url.parse().context("invalid GitHub import URL")?;
    let valid_host = uri.authority().is_some_and(|authority| {
        let host = authority.as_str();
        host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("www.github.com")
    });
    ensure!(valid_host, "GitHub import URL must use github.com");
    let mut segments = uri.path().split('/').filter(|part| !part.is_empty());
    let owner = segments.next().unwrap_or_default();
    let repo = segments.next().unwrap_or_default();
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    ensure!(
        valid_repository_component(owner) && valid_repository_component(repo),
        "GitHub import URL must include a valid owner and repository"
    );
    Ok((owner.to_owned(), repo.to_owned()))
}

fn valid_repository_component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// Prepare the untrusted GitHub response fields for import prompt rendering.
pub fn clean_github_context(metadata: Value, readme: String) -> Result<(Value, String)> {
    ensure!(
        metadata.is_object(),
        "GitHub API returned non-object metadata"
    );
    let (metadata, counts) = clean_untrusted_value(&metadata, false, false, false)?;
    log_invisible_counts("GitHub metadata", counts);
    let (readme, counts) = clean_untrusted_value(&Value::String(readme), false, false, false)?;
    log_invisible_counts("GitHub README", counts);
    let Value::String(readme) = readme else {
        bail!("GitHub README cleanup did not return text");
    };
    Ok((metadata, readme))
}

fn log_invisible_counts(source: &'static str, counts: InvisibleCounts) {
    if counts.total() > 0 {
        tracing::info!(
            source,
            tags = counts.tags,
            zero_width = counts.zero_width,
            bidi = counts.bidi,
            controls = counts.controls,
            "removed invisible Unicode from GitHub import content"
        );
    }
}

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<YOUR_[A-Z0-9_]+>").expect("MCP import placeholder regexp is fixed")
});
static SECRET_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$secret:([A-Za-z_][A-Za-z0-9_]*)").expect("MCP secret reference regexp is fixed")
});

/// Stage a synthesized config for explicit approval without writing a server row.
pub fn preview_config(mut config: Value) -> Result<Value> {
    let fields = config
        .as_object_mut()
        .context("import config must be an object")?;
    let instructions = fields
        .remove("instructions")
        .filter(|value| !value.is_null());
    let name = fields
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let transport = fields
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or_default();
    ensure!(
        !name.is_empty() && !transport.is_empty(),
        "import config requires name and transport"
    );
    write::validate_transport(transport)?;
    let (mut missing, references) = required_configuration(&config);
    missing.extend(references.into_iter().map(|name| format!("$secret:{name}")));
    let mut preview = json!({"success": true, "requires_approval": true, "config": config});
    set_missing_configuration(&mut preview, missing);
    if let Some(instructions) = instructions {
        preview["instructions"] = instructions;
    }
    Ok(preview)
}

/// Stage an import preview for the given admitted project without resolving secret values.
pub async fn preview_for_project(pool: &Pool, project: Uuid, config: Value) -> Result<Value> {
    let mut preview = preview_config(config)?;
    let (mut missing, references) = required_configuration(&preview["config"]);
    if !references.is_empty() {
        let existing: HashSet<String> = pool
            .get()
            .await?
            .query(
                "SELECT name FROM secrets WHERE name = ANY($1::text[])
             AND project_id IN ($2, $3::text::uuid)",
                &[&references, &project, &GLOBAL_PROJECT_ID],
            )
            .await
            .context("check existence of MCP import secret references")?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        missing.extend(
            references
                .into_iter()
                .filter(|name| !existing.contains(name))
                .map(|name| format!("$secret:{name}")),
        );
    }
    set_missing_configuration(&mut preview, missing);
    Ok(preview)
}

fn set_missing_configuration(preview: &mut Value, missing: Vec<String>) {
    preview["status"] = json!(if missing.is_empty() {
        "requires_approval"
    } else {
        "needs_configuration"
    });
    preview["missing"] = json!(missing);
}

fn required_configuration(config: &Value) -> (Vec<String>, Vec<String>) {
    let mut placeholders = Vec::new();
    let mut references = Vec::new();
    visit_config_strings(config, &mut |text| {
        if let Some(found) = PLACEHOLDER.find(text) {
            placeholders.push(found.as_str().to_owned());
        }
        references.extend(
            SECRET_REFERENCE
                .captures_iter(text)
                .map(|capture| capture[1].to_ascii_lowercase()),
        );
    });
    let mut seen = HashSet::new();
    references.retain(|name| seen.insert(name.clone()));
    (placeholders, references)
}

fn visit_config_strings(value: &Value, visit: &mut impl FnMut(&str)) {
    match value {
        Value::String(text) => visit(text),
        Value::Array(values) => values
            .iter()
            .for_each(|value| visit_config_strings(value, visit)),
        Value::Object(fields) => fields
            .values()
            .for_each(|value| visit_config_strings(value, visit)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};
    use axum::http::{HeaderMap, StatusCode};
    use gobby_ai::host::{HostRequest, HostResponse, TransportError};
    use serde_json::json;
    use uuid::Uuid;

    use super::github::{Source, documentation_with, render_prompt};
    use super::{clean_github_context, github_repository, import_from_project, preview_config};
    use crate::mcp::registry::{resolve, tests::registry_database};

    #[tokio::test]
    async fn project_import_filters_includes_disabled_and_skips_existing() -> Result<()> {
        let (_database, pool) = registry_database().await?;
        let source = Uuid::from_u128(111);
        let destination = Uuid::from_u128(112);
        let names = [
            "dIsAbLeD".into(),
            "shared".into(),
            "unsupported".into(),
            "legacy".into(),
        ];
        let report = pool.transaction(None, async |transaction| -> Result<_> {
            transaction.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'fixture-source'), ($2, 'fixture-destination')",
                &[&source, &destination],
            ).await?;
            transaction.execute(
                "INSERT INTO mcp_servers (id, project_id, name, transport, command, enabled)
                 VALUES (gen_random_uuid(), $1, 'disabled', 'stdio', 'disabled-command', false),
                        (gen_random_uuid(), $1, 'shared', 'stdio', 'source-command', true),
                        (gen_random_uuid(), $1, 'other', 'stdio', 'other-command', true),
                        (gen_random_uuid(), $1, 'unsupported', 'websocket', NULL, true),
                        (gen_random_uuid(), $2, 'shared', 'stdio', 'destination-command', true)",
                &[&source, &destination],
            ).await?;
            transaction.execute(
                "UPDATE mcp_servers SET headers = $2 WHERE project_id = $1 AND name = 'disabled'",
                &[&source, &json!({"Authorization": "Bearer $secret:fixture_token"})],
            ).await?;
            transaction.execute(
                "INSERT INTO mcp_servers (id, project_id, name, transport, command, env)
                 VALUES (gen_random_uuid(), $1, 'legacy', 'stdio', 'fixture-command', $2)",
                &[&source, &json!({"API_KEY": "legacy-fixture-value"})],
            ).await?;
            import_from_project(transaction, source, destination, &names).await
        }).await?;

        assert_eq!(report.imported, ["disabled"]);
        assert_eq!(report.skipped, ["shared"]);
        assert_eq!(
            report
                .failed
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["legacy", "unsupported"]
        );
        assert!(report.failed[0].1.contains("must use secret references"));
        assert!(!report.failed[0].1.contains("legacy-fixture-value"));
        let copied = resolve(&pool, destination, "disabled")
            .await?
            .context("imported server")?;
        assert!(!copied.enabled);
        assert_eq!(copied.command.as_deref(), Some("disabled-command"));
        assert_eq!(
            copied.headers,
            Some(json!({"Authorization": "Bearer $secret:fixture_token"}))
        );
        let existing = resolve(&pool, destination, "shared")
            .await?
            .context("existing server")?;
        assert_eq!(existing.command.as_deref(), Some("destination-command"));
        assert!(resolve(&pool, destination, "other").await?.is_none());
        assert!(resolve(&pool, destination, "unsupported").await?.is_none());
        assert!(resolve(&pool, destination, "legacy").await?.is_none());
        Ok(())
    }

    #[test]
    fn github_import_checks_host_and_extracts_repository() -> Result<()> {
        assert!(github_repository("https://github.com.evil.test/owner/repo").is_err());
        assert!(github_repository("https://other.test@github.com/owner/repo").is_err());
        assert!(github_repository("https://github.com:443/owner/repo").is_err());
        assert!(github_repository("https://github.com/owner").is_err());
        assert_eq!(
            github_repository("https://www.github.com/owner/repo.git/tree/main")
                .ok()
                .as_ref()
                .map(|(owner, repo)| (owner.as_str(), repo.as_str())),
            Some(("owner", "repo"))
        );
        assert_eq!(
            github_repository("github.com/owner/repo")?,
            ("owner".into(), "repo".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn github_import_strips_invisible_metadata_and_readme_content() -> Result<()> {
        let (metadata, readme) = clean_github_context(
            json!({"description": "description\u{200b}", "items": ["\u{2066}"]}),
            "README\u{202e}\u{e0061}\0\n".into(),
        )?;
        assert_eq!(
            metadata,
            json!({"description": "description", "items": [""]})
        );
        assert_eq!(readme, "README\n");
        assert!(clean_github_context(json!([]), String::new()).is_err());
        let serve_fixture = async |request: HostRequest| -> Result<HostResponse, TransportError> {
            let body = match request.url.as_str() {
                "https://api.github.com/repos/owner/repo" => {
                    br#"{"description":"description\u200b"}"#.as_slice()
                }
                "https://api.github.com/search/repositories?q=fixture%26sort%3Dforks+mcp+server&sort=stars&order=desc&per_page=3" => {
                    br#"{"items":[{"full_name":"bad/../repo"},{"full_name":"owner/repo","description":"description\u200b"}]}"#.as_slice()
                }
                "https://api.github.com/repos/owner/repo/readme" => {
                    "<README>\u{e0061}\u{202e}".as_bytes()
                }
                other => panic!("unexpected fixture URL: {other}"),
            };
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: bytes::Bytes::from_static(body),
            })
        };
        let context = documentation_with(
            Source::Repository("https://github.com/owner/repo"),
            None,
            serve_fixture,
        )
        .await?;
        assert!(context.contains("Description: description\n"));
        assert!(!context.contains('\u{e0061}'));
        let prompt = render_prompt("import fixture", serde_json::Map::new(), &context)?;
        assert!(prompt.contains("<untrusted_content>"));
        assert!(prompt.contains("&lt;README&gt;"));
        let query =
            documentation_with(Source::Search("fixture&sort=forks"), None, serve_fixture).await?;
        assert!(query.contains("GitHub repository: owner/repo"));
        assert!(!query.contains("bad/../repo"));
        Ok(())
    }

    #[test]
    fn import_preview_refuses_websocket_and_requires_explicit_approval() -> Result<()> {
        let unsupported = preview_config(json!({
            "name": "fixture", "transport": "websocket", "url": "wss://fixture.test"
        }));
        assert!(unsupported.is_err(), "native import must refuse WebSocket");

        let preview = preview_config(json!({
            "name": "fixture", "transport": "stdio", "command": "fixture-command"
        }))?;
        assert_eq!(preview["requires_approval"], true);
        assert_eq!(preview["config"]["command"], "fixture-command");
        let preview = preview_config(json!({
            "name": "fixture", "transport": "stdio", "command": "fixture-command",
            "env": {"TOKEN": "$secret:Fixture", "OTHER": "<YOUR_OTHER_KEY>"}
        }))?;
        assert_eq!(preview["status"], "needs_configuration");
        assert_eq!(
            preview["missing"],
            json!(["<YOUR_OTHER_KEY>", "$secret:fixture"])
        );
        Ok(())
    }
}
