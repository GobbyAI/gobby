//! The hub's edit-trigger run: indexes the files an edit notified, in process, as
//! `gcode index --project <root> --files=… --skip-if-locked` indexes them for the
//! trigger in src/gobby/code_index/trigger.py (`_flush`). The state machine that batches
//! and retries lives in gobby-codeindex (`jobs::trigger`), which calls this per batch.
//!
//! Identity comes from the root's own markers, as that child resolves it: a project id,
//! or an isolated overlay's id with its parent. Locks are the per-file advisory locks a
//! `--files` run takes, with the brief index-flush wait, so a file another run holds comes
//! back busy instead of blocking the batch. Work that timed-out CLI runs queued on disk runs
//! first, before the batch takes a lock of its own.
//!
//! Differences from that child:
//! - The checkout fence runs before any file of the root is read, and an overlay is fenced on
//!   its parent's checkout. The child fences only its primary writes.
//! - Queued work whose path resolves outside the root is dropped. The child's guard reads only
//!   the path's text, so it follows a link out of the root.
//! - A queued whole-tree run takes as long as it needs. The child was killed after 30 s.
//! - Missing vectors are left to the sync job, as every projection is.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use gobby_core::config::{FalkorConfig, IndexingConfig};
use gobby_core::degradation::redact_terminal_output;

use crate::cli_error::CliError;
use crate::commands::index::{RunIndexLockedOutput, run_index_locked};
use crate::config::{Context, ProjectIndexScope, resolve_project_identity};
use crate::db;
use crate::index::api::{IndexDegradation, IndexRequest};
use crate::index::checkout_fence::require_registered_checkout;
use crate::index_lock::{
    IndexLockPolicy, IndexLockResult, lock_project_files, normalize_file_lock_path,
    with_project_lock,
};
use crate::index_pending::{self, Batch};

/// The most bytes of one text a warning quotes.
const LOG_TEXT_BYTES: usize = 1_000;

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
/// indexed nor busy. Projections are left to the sync job, except that a deleted overlay file's
/// versions leave `falkor`'s graph now: no later sync visits a path nothing selects.
pub fn index_files(
    database_url: &str,
    hub_machine: &str,
    root: &Path,
    files: &[PathBuf],
    indexing: &IndexingConfig,
    falkor: Option<&FalkorConfig>,
) -> Result<Vec<PathBuf>, TriggerError> {
    index_batch(
        database_url,
        hub_machine,
        root,
        files,
        indexing,
        falkor,
        None,
    )
    .map_err(|error| trigger_error(&error, database_url))
}

pub fn index_files_fenced(
    database_url: &str,
    hub_machine: &str,
    root: &Path,
    files: &[PathBuf],
    indexing: &IndexingConfig,
    falkor: Option<&FalkorConfig>,
    lease: &crate::db::IndexLease,
) -> Result<Vec<PathBuf>, TriggerError> {
    index_batch(
        database_url,
        hub_machine,
        root,
        files,
        indexing,
        falkor,
        Some(lease),
    )
    .map_err(|error| trigger_error(&error, database_url))
}

fn index_batch(
    database_url: &str,
    hub_machine: &str,
    root: &Path,
    files: &[PathBuf],
    indexing: &IndexingConfig,
    falkor: Option<&FalkorConfig>,
    lease: Option<&crate::db::IndexLease>,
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
    ctx.index_lease = lease.cloned();
    ctx.falkordb = falkor.map(|falkor| crate::config::FalkorConfig {
        host: falkor.host.clone(),
        port: falkor.port,
        password: falkor.password.clone(),
        graph_name: crate::config::FALKORDB_GRAPH_NAME.to_owned(),
    });
    require_checkout(&ctx)?;
    ctx.admit_index_effect()?;
    drain_queue(&ctx)?;

    // A linked worktree's identity root can sit above `root`, so each file is mapped to its
    // path under the identity root and a busy one is reported as it was named.
    let requested: Vec<(PathBuf, &PathBuf)> = files
        .iter()
        .filter_map(|file| Some((batch_path(&ctx.project_root, &root.join(file))?, file)))
        .collect();
    let paths: Vec<PathBuf> = requested.iter().map(|(path, _)| path.clone()).collect();
    let busy = index_paths(&ctx, &paths)?;
    Ok(requested
        .into_iter()
        .filter(|(path, _)| busy.contains(path))
        .map(|(_, file)| file.clone())
        .collect())
}

/// Runs the work earlier timed-out runs queued for the project: the named paths, then each
/// whole-tree run. An entry is settled once its work is done, and waits for the next batch
/// while a lock is busy. The caller holds no lock, since a whole-tree run needs the project's.
fn drain_queue(ctx: &Context) -> anyhow::Result<()> {
    let root = &ctx.project_root;
    let mut named = Vec::new();
    let mut whole_tree = Vec::new();
    for entry in index_pending::take(&index_pending::pending_dir(&ctx.project_id)?)? {
        match &entry.batch {
            Batch::Paths { paths } => {
                let paths: Vec<PathBuf> = paths
                    .iter()
                    .filter_map(|path| batch_path(root, &root.join(path)))
                    .collect();
                named.push((entry, paths));
            }
            Batch::WholeTree { path_filter, full } => {
                let filter = path_filter
                    .as_ref()
                    .map(|filter| normalize_file_lock_path(root, &root.join(filter)))
                    .transpose();
                let full = *full;
                match filter {
                    Ok(filter) => whole_tree.push((entry, filter, full)),
                    // Never run without its filter: that would index what nobody queued.
                    Err(_) => {
                        log::warn!(
                            "Code index edit batch at {}: dropped a queued run whose path is \
                             outside the root",
                            log_root(root)
                        );
                        ctx.admit_index_effect()?;
                        index_pending::settle(&entry)?;
                    }
                }
            }
        }
    }

    let paths: BTreeSet<PathBuf> = named.iter().flat_map(|(_, paths)| paths.clone()).collect();
    let busy = index_paths(ctx, &Vec::from_iter(paths))?;
    for (entry, paths) in &named {
        if !paths.iter().any(|path| busy.contains(path)) {
            ctx.admit_index_effect()?;
            index_pending::settle(entry)?;
        }
    }

    for (entry, filter, full) in whole_tree {
        let policy = IndexLockPolicy::brief_index_flush_try();
        match with_project_lock(ctx, policy, || run(ctx, filter, Vec::new(), full))? {
            IndexLockResult::Acquired(()) => {
                ctx.admit_index_effect()?;
                index_pending::settle(&entry)?;
            }
            IndexLockResult::Busy(_) => break,
        }
    }
    Ok(())
}

/// Indexes those of `paths` whose locks are free, and returns the busy ones.
fn index_paths(ctx: &Context, paths: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    let locks = lock_project_files(ctx, paths, IndexLockPolicy::brief_index_flush_try())?;
    if !locks.acquired_files.is_empty() {
        run(ctx, None, locks.acquired_files, false)?;
    }
    Ok(locks.busy_files)
}

/// One index run under locks the caller holds. The index keeps its result when the graph
/// cleanup for deleted files fails, so that failure is a warning.
fn run(
    ctx: &Context,
    path_filter: Option<PathBuf>,
    explicit_files: Vec<PathBuf>,
    full: bool,
) -> anyhow::Result<()> {
    let output = run_index_locked(
        ctx,
        IndexRequest {
            project_root: ctx.project_root.clone(),
            path_filter,
            explicit_files,
            full,
            require_cpp_semantics: false,
            sync_projections: false,
        },
    )?;
    if let RunIndexLockedOutput::IndexOnly(outcome) = output
        && outcome
            .degraded
            .iter()
            .any(|part| matches!(part, IndexDegradation::ProjectionCleanupFailed { .. }))
    {
        log::warn!("{}", cleanup_warning(&ctx.project_root));
    }
    Ok(())
}

/// Fixed text: the store's own error could quote its address or credentials.
fn cleanup_warning(root: &Path) -> String {
    format!(
        "Code index edit batch at {}: graph cleanup failed; deleted files stay in the graph",
        log_root(root)
    )
}

/// The first line of `text`, cut to what a warning may quote. Redact `text` first: half a
/// connection string is no longer recognised as one.
pub fn log_line(text: &str) -> String {
    let line = text.split(['\n', '\r']).next().unwrap_or_default();
    if line.len() <= LOG_TEXT_BYTES {
        return line.to_owned();
    }
    let mut end = LOG_TEXT_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [truncated]", &line[..end])
}

/// `root` as a warning names it. A directory name may hold a line break, which would start a
/// second log line.
pub fn log_root(root: &Path) -> String {
    log_line(&root.display().to_string().replace(char::is_control, "?"))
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
