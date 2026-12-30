//! Deletes and republishes one bundled definition kind in a single transaction.

use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};

use super::agents::sync_agents;
use super::pipelines::{embedded_pipeline_files, sync_pipelines};
use super::revisions::{RegistryWriteError, touch_revision_in_pool};
use super::rule_store::RegexExtractor;
use super::rules::{migrate_rule_delivery_dispositions, sync_embedded_rules_in};
use super::startup::embedded_agents;
use super::store_handle::StoreHandle;
use super::variables::{embedded_variable_files, sync_bundled_in};

/// The definition kinds a reinstall can replace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReinstallKind {
    Agents,
    Pipelines,
    Rules,
    Variables,
}

impl ReinstallKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Pipelines => "pipelines",
            Self::Rules => "rules",
            Self::Variables => "variables",
        }
    }

    /// Deletes the live rows this kind's bundled sync owns. Definitions from MCP, HTTP and
    /// imports share the source `installed`, so the tag decides.
    fn delete_owned(self) -> &'static str {
        match self {
            Self::Agents => {
                "DELETE FROM agent_definitions
                 WHERE project_id IS NULL AND deleted_at IS NULL AND source = 'installed'
                   AND tags @> '[\"gobby\"]'::jsonb"
            }
            Self::Pipelines => {
                "DELETE FROM pipeline_definitions
                 WHERE project_id IS NULL AND deleted_at IS NULL
                   AND source IN ('installed', 'template') AND tags @> '[\"gobby\"]'::jsonb"
            }
            Self::Rules => {
                "DELETE FROM rule_definitions
                 WHERE project_id IS NULL AND deleted_at IS NULL AND source = 'installed'
                   AND tags @> '[\"gobby\"]'::jsonb"
            }
            Self::Variables => {
                "DELETE FROM session_variable_defaults
                 WHERE project_id IS NULL AND deleted_at IS NULL AND source = 'installed'
                   AND tags @> '[\"gobby\"]'::jsonb"
            }
        }
    }
}

/// What one replaced kind deleted and published.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reinstalled {
    pub deleted: u64,
    pub published: usize,
    pub warnings: Vec<String>,
}

/// Replaces the bundled rows of `kind`. An error leaves every row as it was.
pub async fn reinstall_embedded(
    pool: &Pool,
    kind: ReinstallKind,
    extract: RegexExtractor,
) -> Result<Reinstalled, String> {
    FenceCapture::current()
        .unwrap_or_else(|| pool.capture_fence())
        .scope(replace(pool, kind, extract))
        .await
}

async fn replace(
    pool: &Pool,
    kind: ReinstallKind,
    extract: RegexExtractor,
) -> Result<Reinstalled, String> {
    // The migration has a connection of its own, so it comes before the transaction that
    // locks the rules.
    if kind == ReinstallKind::Rules {
        joined(kind, migrate_rule_delivery_dispositions(pool).await.errors)?;
    }
    pool.transaction(None, async |txn| {
        let deleted = delete(txn, kind).await?;
        let (published, warnings, errors) = publish(StoreHandle::Held(txn), kind, extract).await;
        joined(kind, errors).map_err(RegistryWriteError::Report)?;
        Ok::<_, RegistryWriteError>(Reinstalled {
            deleted,
            published,
            warnings,
        })
    })
    .await
    .map_err(RegistryWriteError::message)
}

async fn delete(txn: &Transaction<'_>, kind: ReinstallKind) -> Result<u64, TransactionError> {
    let steps = kind == ReinstallKind::Agents
        && txn
            .query_opt(
                "SELECT 1 FROM agent_step_workflows s
                 JOIN agent_definitions d ON d.id = s.agent_definition_id
                 WHERE d.project_id IS NULL AND d.deleted_at IS NULL AND d.source = 'installed'
                   AND d.tags @> '[\"gobby\"]'::jsonb
                 LIMIT 1",
                &[],
            )
            .await?
            .is_some();
    let deleted = txn.execute(kind.delete_owned(), &[]).await?;
    if deleted > 0 {
        touch_revision_in_pool(txn, kind.name()).await?;
    }
    if steps {
        touch_revision_in_pool(txn, "agent_step_workflows").await?;
    }
    Ok(deleted)
}

async fn publish(
    store: StoreHandle<'_, '_>,
    kind: ReinstallKind,
    extract: RegexExtractor,
) -> (usize, Vec<String>, Vec<String>) {
    match kind {
        ReinstallKind::Agents => {
            let report = sync_agents(store, &embedded_agents(), extract).await;
            (report.synced + report.updated, Vec::new(), report.errors)
        }
        ReinstallKind::Pipelines => {
            let files: Vec<_> = embedded_pipeline_files().collect();
            let report = sync_pipelines(store, &files).await;
            (report.synced + report.updated, Vec::new(), report.errors)
        }
        ReinstallKind::Rules => {
            let report = sync_embedded_rules_in(store, extract).await;
            (
                report.synced + report.updated,
                report.warnings,
                report.errors,
            )
        }
        ReinstallKind::Variables => {
            let report = sync_bundled_in(store, &embedded_variable_files()).await;
            (report.synced + report.updated, Vec::new(), report.errors)
        }
    }
}

fn joined(kind: ReinstallKind, errors: Vec<String>) -> Result<(), String> {
    if errors.is_empty() {
        return Ok(());
    }
    let errors: Vec<_> = errors
        .iter()
        .map(|error| format!("{}: {error}", kind.name()))
        .collect();
    Err(errors.join("; "))
}
