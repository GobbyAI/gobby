//! The hub's edit-trigger run: indexes the files an edit notified, in process, as
//! `gcode index --project <root> --files=… --skip-if-locked` indexes them for the
//! trigger in src/gobby/code_index/trigger.py (`_flush`). The state machine that batches
//! and retries lives in gobby-codeindex (`jobs::trigger`), which calls this per batch.
//!
//! Identity comes from the root's own markers, as that child resolves it: a project id,
//! or an isolated overlay's id with its parent. Locks are the per-file advisory locks a
//! `--files` run takes, with the brief index-flush wait, so a file another run holds comes
//! back busy instead of blocking the batch.
//!
//! Differences from that child:
//! - The checkout fence runs before any file of the root is read, and an overlay is fenced on
//!   its parent's checkout. The child fences only its primary writes.
//! - Paths that earlier timed-out CLI runs queued stay queued for the next `gcode index`.
//! - Missing vectors are left to the sync job, as every projection is.

use std::fmt;
use std::path::{Path, PathBuf};

use gobby_core::config::{FalkorConfig, IndexingConfig};
use gobby_core::degradation::redact_terminal_output;

use crate::cli_error::CliError;
use crate::commands::index::run_index_locked;
use crate::config::{Context, ProjectIndexScope, resolve_project_identity};
use crate::db;
use crate::index::api::IndexRequest;
use crate::index::checkout_fence::require_registered_checkout;
use crate::index_lock::{IndexLockPolicy, lock_project_files, normalize_file_lock_path};

/// Why a batch indexed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerError {
    /// The checkout fence refused the root: `checkout_required` or `checkout_mismatch`.
    /// The trigger suspends the root until its markers or files change.
    Checkout(String),
    /// Any other failure, without credentials. The trigger retries the batch with backoff.
    Failed(String),
}

impl fmt::Display for TriggerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Checkout(code) => write!(f, "checkout refused: {code}"),
            Self::Failed(message) => write!(f, "index failed: {message}"),
        }
    }
}

impl std::error::Error for TriggerError {}

/// Indexes `files`, each relative to `root`, for `hub_machine` under the operator's
/// `indexing` settings, and returns the ones another run's lock kept busy. With every file
/// busy it indexes nothing and returns them all. A file that [`batch_path`] drops is neither
/// indexed nor busy. Projections are left to the sync job.
pub fn index_files(
    database_url: &str,
    hub_machine: &str,
    root: &Path,
    files: &[PathBuf],
    indexing: &IndexingConfig,
    _falkor: Option<&FalkorConfig>,
) -> Result<Vec<PathBuf>, TriggerError> {
    index_batch(database_url, hub_machine, root, files, indexing)
        .map_err(|error| trigger_error(&error, database_url))
}

fn index_batch(
    database_url: &str,
    hub_machine: &str,
    root: &Path,
    files: &[PathBuf],
    indexing: &IndexingConfig,
) -> anyhow::Result<Vec<PathBuf>> {
    let identity = resolve_project_identity(root)?;
    let mut ctx = Context::for_machine(
        database_url,
        hub_machine,
        &identity.project_id,
        identity.root,
        identity.index_scope,
    );
    ctx.indexing = indexing.clone();
    require_checkout(&ctx)?;

    // A linked worktree's identity root can sit above `root`, so each file is mapped to its
    // path under the identity root and a busy one is reported as it was named.
    let requested: Vec<(PathBuf, &PathBuf)> = files
        .iter()
        .filter_map(|file| Some((batch_path(&ctx.project_root, &root.join(file))?, file)))
        .collect();
    let paths: Vec<PathBuf> = requested.iter().map(|(path, _)| path.clone()).collect();
    let locks = lock_project_files(&ctx, &paths, IndexLockPolicy::brief_index_flush_try())?;
    if !locks.acquired_files.is_empty() {
        run_index_locked(
            &ctx,
            IndexRequest {
                project_root: ctx.project_root.clone(),
                path_filter: None,
                explicit_files: locks.acquired_files.clone(),
                full: false,
                require_cpp_semantics: false,
                sync_projections: false,
            },
        )?;
    }
    Ok(requested
        .into_iter()
        .filter(|(path, _)| locks.busy_files.contains(path))
        .map(|(_, file)| file.clone())
        .collect())
}

/// Refuses a root this machine does not register, before any of its files is read. An
/// overlay has no checkout row of its own, so its parent's stands for it.
fn require_checkout(ctx: &Context) -> anyhow::Result<()> {
    let (project_id, root) = match &ctx.index_scope {
        ProjectIndexScope::Single => (&ctx.project_id, &ctx.project_root),
        ProjectIndexScope::Overlay {
            parent_project_id,
            parent_root,
            ..
        } => (parent_project_id, parent_root),
    };
    let mut conn = db::connect_readwrite(&ctx.database_url)?;
    require_registered_checkout(
        &mut conn,
        &db::id_param(&ctx.machine_id)?,
        &db::id_param(project_id)?,
        &root.to_string_lossy(),
    )
}

fn trigger_error(error: &anyhow::Error, database_url: &str) -> TriggerError {
    let refusal = error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<CliError>())
        .find(|cli| [CliError::CHECKOUT_REQUIRED, CliError::CHECKOUT_MISMATCH].contains(&cli.code));
    match refusal {
        Some(cli) => TriggerError::Checkout(cli.code.to_string()),
        None => TriggerError::Failed(redact_terminal_output(
            &format!("{error:#}").replace(database_url, "<hub database>"),
        )),
    }
}

/// `file`, absolute or relative to `root`, as the path under `root` the index records: links
/// are followed, so a link inside the root gives its target's path. `None` for the root
/// itself, a directory, and anything that resolves outside the root. A deleted file keeps
/// its path, so a run can drop its rows.
pub fn batch_path(root: &Path, file: &Path) -> Option<PathBuf> {
    let path = normalize_file_lock_path(root, file).ok()?;
    (!path.as_os_str().is_empty() && !root.join(&path).is_dir()).then_some(path)
}

/// The overlay id the root's isolation marker gives it, or `None` for a root that is not
/// an isolated overlay or has no readable identity. The trigger keeps it in a suspended
/// root's snapshot, as Python's `overlay_project_id_for_root` does.
pub fn overlay_project_id(root: &Path) -> Option<String> {
    gobby_core::project::code_overlay_project_id(root)
}

#[cfg(all(test, gcode_postgres_tests))]
mod tests;
