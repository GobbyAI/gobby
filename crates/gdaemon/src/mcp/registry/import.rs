//! Staging and validation for external MCP imports.

use anyhow::{Result, bail};
use gobby_core::postgres_pool::Transaction;
use serde_json::Value;
use uuid::Uuid;

/// Outcomes of copying explicitly selected server definitions between projects.
#[derive(Default)]
pub struct ProjectImport {
    pub imported: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// Copy config from an admitted source project to an admitted destination.
pub async fn import_from_project(
    _transaction: &Transaction<'_>,
    _source: Uuid,
    _destination: Uuid,
    _names: &[String],
) -> Result<ProjectImport> {
    Ok(ProjectImport::default())
}

/// Identify the GitHub repository before building a GitHub API request.
pub fn github_repository(_url: &str) -> Result<(String, String)> {
    bail!("GitHub repository import is unavailable")
}

/// Prepare the untrusted GitHub response fields for import prompt rendering.
pub fn clean_github_context(metadata: Value, readme: String) -> Result<(Value, String)> {
    Ok((metadata, readme))
}

/// Stage a synthesized config for explicit approval without writing a server row.
pub fn preview_config(config: Value) -> Result<Value> {
    Ok(config)
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};
    use serde_json::json;
    use uuid::Uuid;

    use super::{clean_github_context, github_repository, import_from_project, preview_config};
    use crate::mcp::registry::{resolve, tests::registry_database};

    #[tokio::test]
    async fn project_import_filters_includes_disabled_and_skips_existing() -> Result<()> {
        let (_database, pool) = registry_database().await?;
        let source = Uuid::from_u128(111);
        let destination = Uuid::from_u128(112);
        let names = ["dIsAbLeD".into(), "shared".into(), "unsupported".into()];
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
            import_from_project(transaction, source, destination, &names).await
        }).await?;

        assert_eq!(report.imported, ["disabled"]);
        assert_eq!(report.skipped, ["shared"]);
        assert_eq!(
            report.failed.first().map(|(name, _)| name.as_str()),
            Some("unsupported")
        );
        let copied = resolve(&pool, destination, "disabled")
            .await?
            .context("imported server")?;
        assert!(!copied.enabled);
        assert_eq!(copied.command.as_deref(), Some("disabled-command"));
        let existing = resolve(&pool, destination, "shared")
            .await?
            .context("existing server")?;
        assert_eq!(existing.command.as_deref(), Some("destination-command"));
        assert!(resolve(&pool, destination, "other").await?.is_none());
        assert!(resolve(&pool, destination, "unsupported").await?.is_none());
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

    #[test]
    fn github_import_strips_invisible_metadata_and_readme_content() -> Result<()> {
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
        Ok(())
    }
}
