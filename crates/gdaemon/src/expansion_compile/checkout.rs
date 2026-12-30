use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_plans::guarded_files::PlanFolder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

/// A writer holds the registered checkout and expansion may be retried.
#[derive(Debug, thiserror::Error)]
#[error("prepared checkout registration is busy; retry expansion")]
pub struct CheckoutBusy;

#[derive(Clone, Copy)]
pub(super) enum CheckoutLookup {
    Read,
    Lock,
    Wait,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum CheckoutId {
    Primary,
    Worktree { id: Uuid },
    Clone { id: Uuid },
}

impl CheckoutId {
    pub(super) async fn registered_root(
        self,
        tx: &Transaction<'_>,
        project: Uuid,
        machine: Uuid,
        lookup: CheckoutLookup,
    ) -> Result<PathBuf> {
        let (query, id) = match self {
            Self::Primary => (
                "SELECT root_path FROM project_checkouts WHERE project_id = $1 AND machine_id = $2",
                None,
            ),
            Self::Worktree { id } => (
                "SELECT worktree_path FROM worktrees WHERE project_id = $1 AND machine_id = $2 AND id = $3",
                Some(id),
            ),
            Self::Clone { id } => (
                "SELECT clone_path FROM clones WHERE project_id = $1 AND machine_id = $2 AND id = $3",
                Some(id),
            ),
        };
        let mut args: Vec<&(dyn ToSql + Sync)> = vec![&project, &machine];
        if let Some(id) = &id {
            args.push(id);
        }
        let suffix = match lookup {
            CheckoutLookup::Read => "",
            CheckoutLookup::Lock => " FOR SHARE NOWAIT",
            CheckoutLookup::Wait => " FOR SHARE",
        };
        let row = tx
            .query_opt(&format!("{query}{suffix}"), &args)
            .await
            .map_err(|error| match &error {
                TransactionError::Server(error)
                    if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) =>
                {
                    CheckoutBusy.into()
                }
                TransactionError::Server(error)
                    if matches!(lookup, CheckoutLookup::Wait)
                        && error.code() == Some(&SqlState::QUERY_CANCELED) =>
                {
                    // The bounded wait may reach PostgreSQL's statement timeout first.
                    TransactionError::DeadlinePassed.into()
                }
                TransactionError::DeadlinePassed => error.into(),
                _ => anyhow::anyhow!("prepared checkout registry lookup failed"),
            })?
            .context("prepared checkout is no longer registered")?;
        row.try_get::<_, String>(0)
            .map(PathBuf::from)
            .map_err(|_| anyhow::anyhow!("prepared checkout registry root is invalid"))
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct CheckoutPin {
    #[serde(flatten)]
    pub(super) id: CheckoutId,
    root_digest: String,
}

impl CheckoutPin {
    pub(super) fn capture(id: CheckoutId, folder: &PlanFolder, registered: &Path) -> Result<Self> {
        let root = folder
            .verify_checkout_root(registered)
            .map_err(|_| anyhow::anyhow!("prepared checkout root is unavailable"))?;
        Ok(Self::capture_path(id, &root))
    }

    pub(super) fn capture_path(id: CheckoutId, root: &Path) -> Self {
        Self {
            id,
            root_digest: format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes())),
        }
    }

    pub(super) fn verify(&self, folder: &PlanFolder, registered: &Path) -> Result<()> {
        ensure!(
            Self::capture(self.id, folder, registered)? == *self,
            "prepared checkout root changed"
        );
        Ok(())
    }
}
