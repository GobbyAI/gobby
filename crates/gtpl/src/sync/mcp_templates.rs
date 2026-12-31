//! Publication and database-only refresh of MCP server templates.

mod instances;
mod model;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use gobby_assets::BUNDLED;
use gobby_core::postgres_pool::{FenceCapture, Pool, Savepoint, Transaction, TransactionError};
use gobby_runtime::secrets::SecretStore;
use uuid::Uuid;

use super::BUNDLED_TAG;
use super::revisions::pool_database_error;
use crate::{rule_digest::compute_definition_hash, yaml};

use model::Template;
pub use model::{
    Config as McpTemplateConfig, LaunchConfig, LaunchConfigSource, runtime_launch_config,
};

/// Detect credential-shaped MCP config fields that cannot be copied as stored.
pub use instances::has_unprotected_credential;

/// The transport fields and saved values produced by one template expansion.
pub struct McpTemplateExpansion {
    pub config: McpTemplateConfig,
    pub description: String,
    pub values: BTreeMap<String, String>,
    pub missing_secrets: Vec<String>,
}

/// Expand an enabled template from the instance scope or the shared global scope.
pub async fn expand_installed_template(
    transaction: &Transaction<'_>,
    template_id: Uuid,
    project_id: Uuid,
    values: &BTreeMap<String, String>,
) -> Result<McpTemplateExpansion, String> {
    instances::expand_installed(transaction, template_id, project_id, values).await
}

const GLOBAL_PROJECT_ID: &str = "00000000-0000-0000-0000-000000000002";
const MCP_TEMPLATES_ROOT: &str = "mcp/templates";

type ScanEntry<'a> = Result<(&'a str, PathBuf, Template), String>;

/// Ordered template roots and the scope assigned to the project root.
pub struct McpTemplateScan<'a> {
    pub roots: &'a [PathBuf],
    pub tag: &'a str,
    pub project_id: Option<&'a str>,
    pub project_root: Option<&'a Path>,
}

/// Changes to installed definitions and incompatible legacy instances.
#[derive(Debug, Default)]
pub struct McpTemplateSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub orphaned_global: usize,
    pub errors: Vec<String>,
    pub adoption_skipped: BTreeMap<String, String>,
}

/// Changes to stored instance configuration, without running any server.
#[derive(Debug, Default)]
pub struct McpTemplateRefreshReport {
    pub refreshed: usize,
    pub errors: BTreeMap<String, McpTemplateRefreshError>,
    /// Failure to enumerate instances, before there is an instance ID to report.
    pub scan_error: Option<String>,
}

/// The affected instance and cause of a refresh failure.
#[derive(Debug)]
pub struct McpTemplateRefreshError {
    pub name: String,
    pub project_id: String,
    pub error: String,
}

/// Publish template definitions and adopt compatible legacy instances.
pub async fn sync_bundled_mcp_templates(
    pool: &Pool,
    scan: McpTemplateScan<'_>,
) -> McpTemplateSyncReport {
    let fence = FenceCapture::current().unwrap_or_else(|| pool.capture_fence());
    let mut scopes = BTreeSet::new();
    let mut candidates = Vec::new();
    for root in scan.roots {
        match root.try_exists() {
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => {
                candidates.push(Err(format!(
                    "Failed to read template root '{}': {error}",
                    root.display()
                )));
                continue;
            }
        }
        let scope = if scan
            .project_root
            .is_none_or(|project_root| project_root == root)
        {
            scan.project_id.unwrap_or(GLOBAL_PROJECT_ID)
        } else {
            GLOBAL_PROJECT_ID
        };
        let mut files = Vec::new();
        if let Err(error) = collect_yaml(root, &mut files) {
            candidates.push(Err(format!(
                "Failed to read template root '{}': {error}",
                root.display()
            )));
            continue;
        }
        scopes.insert(scope);
        files.sort();
        for file in files {
            match load_template(&file) {
                Ok(template) => candidates.push(Ok((scope, file, template))),
                Err(error) => candidates.push(Err(format!(
                    "Failed to parse template '{}': {error}",
                    file.display()
                ))),
            }
        }
    }

    let owner = if scan.tag == BUNDLED_TAG {
        BUNDLED_TAG
    } else {
        "user"
    };
    fence
        .scope(reconcile(pool, owner, scopes, candidates))
        .await
}

/// Publish the embedded server templates. `shared_root` is stored as provenance and never read.
pub async fn sync_embedded_mcp_templates(pool: &Pool, shared_root: &Path) -> McpTemplateSyncReport {
    let fence = FenceCapture::current().unwrap_or_else(|| pool.capture_fence());
    let mut assets: Vec<_> = BUNDLED.under(MCP_TEMPLATES_ROOT).collect();
    assets.sort_by_key(|(key, _)| *key);
    let scopes = if assets.is_empty() {
        BTreeSet::new()
    } else {
        BTreeSet::from([GLOBAL_PROJECT_ID])
    };
    let candidates = assets
        .into_iter()
        .filter_map(|(key, bytes)| {
            let relative = Path::new(key);
            if !key.ends_with(".yaml")
                || relative
                    .components()
                    .any(|part| part.as_os_str() == "deprecated")
            {
                return None;
            }
            let file = shared_root.join(relative);
            let template = std::str::from_utf8(bytes)
                .map_err(|error| error.to_string())
                .and_then(parse_template);
            Some(match template {
                Ok(template) => Ok((GLOBAL_PROJECT_ID, file, template)),
                Err(error) => Err(format!(
                    "Failed to parse template '{}': {error}",
                    file.display()
                )),
            })
        })
        .collect();
    fence
        .scope(reconcile(pool, BUNDLED_TAG, scopes, candidates))
        .await
}

async fn reconcile(
    pool: &Pool,
    owner: &str,
    scopes: BTreeSet<&str>,
    candidates: Vec<ScanEntry<'_>>,
) -> McpTemplateSyncReport {
    let mut report = McpTemplateSyncReport::default();
    if scopes.is_empty() {
        report
            .errors
            .extend(candidates.into_iter().filter_map(Result::err));
    } else {
        if let Err(error) = publish(pool, owner, &scopes, &candidates, &mut report).await {
            if report.errors.is_empty() {
                report
                    .errors
                    .extend(candidates.into_iter().filter_map(Result::err));
            }
            report
                .errors
                .push(format!("Failed to publish MCP templates: {error}"));
        }
    }
    if let Err(error) = instances::adopt_legacy(pool, &mut report).await {
        report
            .errors
            .push(format!("Failed to scan legacy MCP instances: {error}"));
    }
    report
}

/// Refresh installed template instance rows from their persisted definitions.
pub async fn refresh_template_instances(
    pool: &Pool,
    store: &SecretStore,
) -> McpTemplateRefreshReport {
    instances::refresh(pool, store, instances::RefreshMode::TemplateSync).await
}

/// Reconcile instances using the native registry's transport and scope rules.
pub async fn refresh_native_registry_instances(
    pool: &Pool,
    store: &SecretStore,
) -> McpTemplateRefreshReport {
    instances::refresh(pool, store, instances::RefreshMode::NativeRegistry).await
}

/// Adds the `.yaml` files under `directory`, without anything named `deprecated`.
pub fn collect_yaml(directory: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !directory.metadata()?.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name() == "deprecated" {
            continue;
        }
        let is_directory = entry.file_type()?.is_dir();
        let path = entry.path();
        if entry.file_name().as_encoded_bytes().ends_with(b".yaml") {
            files.push(path.clone());
        }
        if is_directory {
            collect_yaml(&path, files)?;
        }
    }
    Ok(())
}

fn load_template(path: &Path) -> Result<Template, String> {
    let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
    parse_template(&text)
}

fn parse_template(text: &str) -> Result<Template, String> {
    Template::parse(&yaml::decode(text)?)
}

async fn publish(
    pool: &Pool,
    owner: &str,
    scopes: &BTreeSet<&str>,
    candidates: &[ScanEntry<'_>],
    report: &mut McpTemplateSyncReport,
) -> Result<(), String> {
    let committed = pool
        .transaction_with_savepoints(None, async |transaction| {
            // Keep precedence and pruning consistent with other writers while readers
            // continue to see the last committed inventory.
            transaction
                .execute("LOCK TABLE mcp_server_templates IN EXCLUSIVE MODE", &[])
                .await?;
            let mut committed = McpTemplateSyncReport::default();
            let mut present = BTreeMap::<&str, Vec<&str>>::new();
            for candidate in candidates {
                let (scope, path, template) = match candidate {
                    Ok(candidate) => candidate,
                    Err(error) => {
                        report.errors.push(error.clone());
                        continue;
                    }
                };
                present.entry(scope).or_default().push(&template.name);
                match transaction
                    .with_savepoint(async |entry| publish_file(entry, owner, scope, path, template).await)
                    .await?
                {
                    Ok(Publication::Created) => committed.synced += 1,
                    Ok(Publication::Updated) => committed.updated += 1,
                    Ok(Publication::Skipped) => committed.skipped += 1,
                    Err(error) => report.errors.push(error),
                }
            }
            if report.errors.is_empty() {
                for scope in scopes {
                    let names = present.get(scope).map_or(&[][..], Vec::as_slice);
                    let deleted = transaction
                        .execute(
                            "DELETE FROM mcp_server_templates
                         WHERE owner = $1 AND project_id = $2::text::uuid AND NOT (name = ANY($3::text[]))",
                            &[&owner, scope, &names],
                        )
                        .await?;
                    let deleted = usize::try_from(deleted).map_err(|_| PublishBatchError::PruneCount)?;
                    committed.orphaned += deleted;
                    if *scope == GLOBAL_PROJECT_ID {
                        committed.orphaned_global += deleted;
                    }
                }
            }
            Ok(committed)
        })
        .await
        .map_err(PublishBatchError::message)?;
    report.synced = committed.synced;
    report.updated = committed.updated;
    report.skipped = committed.skipped;
    report.orphaned = committed.orphaned;
    report.orphaned_global = committed.orphaned_global;
    Ok(())
}

enum PublishBatchError {
    Database(TransactionError),
    PruneCount,
}

impl From<TransactionError> for PublishBatchError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl PublishBatchError {
    fn message(self) -> String {
        match self {
            Self::Database(error) => pool_database_error(error),
            Self::PruneCount => "Prune count exceeds usize".to_owned(),
        }
    }
}

enum Publication {
    Created,
    Updated,
    Skipped,
}

async fn publish_file(
    transaction: &Savepoint<'_>,
    owner: &str,
    scope: &str,
    path: &Path,
    template: &Template,
) -> Result<Publication, String> {
    let named = |error: &str| format!("Failed to sync template '{}': {error}", template.name);
    let visible = transaction
        .query_opt(
            "SELECT project_id = $2::text::uuid, owner, definition_hash
         FROM mcp_server_templates WHERE name = $1
           AND project_id IN ($2::text::uuid, $3::text::uuid)
         ORDER BY (project_id = $2::text::uuid) DESC LIMIT 1",
            &[&template.name, &scope, &GLOBAL_PROJECT_ID],
        )
        .await
        .map_err(|error| named(&pool_database_error(error)))?;
    let exact = visible.as_ref().filter(|row| row.get::<_, bool>(0));
    if owner == BUNDLED_TAG && exact.is_some_and(|row| row.get::<_, &str>(1) != BUNDLED_TAG) {
        return Ok(Publication::Skipped);
    }
    if owner != BUNDLED_TAG
        && !template.override_bundled
        && visible
            .as_ref()
            .is_some_and(|row| row.get::<_, &str>(1) == BUNDLED_TAG)
    {
        return Err(format!(
            "Project workflow definition '{}' conflicts with a bundled Gobby template. Add `override: true` to the project-local copy to make the override explicit.",
            template.name
        ));
    }
    let path = path
        .to_str()
        .ok_or_else(|| named("source path is not UTF-8"))?;
    let definition = template.definition().to_string();
    let hash = compute_definition_hash(&definition).map_err(|error| named(&error.to_string()))?;
    let outcome = match exact {
        None => Publication::Created,
        Some(row) if row.get::<_, &str>(1) != owner || row.get::<_, &str>(2) != hash => {
            Publication::Updated
        }
        Some(_) => Publication::Skipped,
    };
    transaction
        .execute(
            "INSERT INTO mcp_server_templates
             (id, name, project_id, owner, source_path, definition, definition_hash, enabled)
         VALUES (gen_random_uuid(), $1, $2::text::uuid, $3, $4, $5::text::jsonb, $6, $7)
         ON CONFLICT (name, project_id) DO UPDATE SET owner = EXCLUDED.owner,
             source_path = EXCLUDED.source_path,
             definition = CASE WHEN mcp_server_templates.owner = 'gobby'
                               AND mcp_server_templates.definition_hash = EXCLUDED.definition_hash
                               THEN mcp_server_templates.definition ELSE EXCLUDED.definition END,
             definition_hash = EXCLUDED.definition_hash, updated_at = now()
         WHERE (mcp_server_templates.owner, mcp_server_templates.source_path,
                mcp_server_templates.definition_hash) IS DISTINCT FROM
               (EXCLUDED.owner, EXCLUDED.source_path, EXCLUDED.definition_hash)",
            &[
                &template.name,
                &scope,
                &owner,
                &path,
                &definition,
                &hash,
                &template.enabled,
            ],
        )
        .await
        .map_err(|error| named(&pool_database_error(error)))?;
    Ok(outcome)
}

fn db_error(error: tokio_postgres::Error) -> String {
    // PostgreSQL error details can contain the row being written.
    match error.code() {
        Some(code) => format!("database error ({})", code.code()),
        None => "database connection error".to_owned(),
    }
}
