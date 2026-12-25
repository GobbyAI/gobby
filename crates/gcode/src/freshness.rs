use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use crate::config::{Context, ProjectIndexScope};
use crate::db;
use crate::index::{api, hasher};
use crate::index_lock::{self, IndexLockPolicy, IndexLockResult};
use crate::models::Symbol;
use crate::projection::retire;
use crate::visibility;

const INFLIGHT_ENV: &str = "GCODE_FRESHNESS_INFLIGHT";

/// Stale paths a whole-project read reconciles inline. Past this many, a
/// `ProjectRead` answers from the indexed rows and reports the backlog as
/// `Deferred`, so one read cannot stall on the work a large checkout change queued.
pub(crate) const FOREGROUND_STALE_BUDGET: usize = 50;

/// Wall time a `ProjectRead` refresh may start new work in. Past it an overlay
/// refresh stops at preparation checkpoints and before its next file. Any
/// refresh stops before its next local-import lookup, then the read reports the
/// backlog as `Deferred`. A primary checkout's per-file apply is shared with the
/// hub and reconciles orphans over the whole present set.
const FOREGROUND_REFRESH_DEADLINE: Duration = Duration::from_secs(5);

pub enum FreshnessScope {
    Project,
    /// Whole-project freshness for a read-only navigation lane. A refresh that
    /// would reconcile more than `FOREGROUND_STALE_BUDGET` paths is deferred when
    /// the project already has indexed rows to serve.
    ProjectRead,
    Files(Vec<PathBuf>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreshnessStatus {
    Checked,
    /// The refresh was skipped because another indexer holds the project lock,
    /// carrying that holder's identity when it could be read.
    SkippedBusy(Option<String>),
    Degraded(String),
    /// This checkout cannot refresh the index, and these paths are stale: their
    /// visible rows serve bytes the worktree no longer has, or the worktree holds
    /// indexable files no row serves.
    Stale(Vec<String>),
    /// A read deferred its refresh: this many paths are stale, more than the
    /// foreground budget. The read served the indexed rows; `gcode index` catches
    /// the index up.
    Deferred(usize),
}

impl FreshnessStatus {
    /// Warning for a read that deferred its refresh past the foreground budget.
    pub fn deferred_warning(&self) -> Option<String> {
        let Self::Deferred(behind) = self else {
            return None;
        };
        Some(format!(
            "warning: gcode index is {behind} path(s) behind the worktree, more than a read \
             refreshes inline; serving existing index (run gcode index to catch up)"
        ))
    }

    /// Warning text for a refresh skipped by a busy index lock, naming the
    /// holder when one was identified.
    ///
    /// Both CLIs that surface this warning render it here so the two cannot
    /// drift apart.
    pub fn busy_warning(&self) -> Option<String> {
        let Self::SkippedBusy(holder) = self else {
            return None;
        };
        Some(match holder {
            Some(holder) => format!(
                "warning: gcode index refresh already running; reading existing index ({holder})"
            ),
            None => {
                "warning: gcode index refresh already running; reading existing index".to_string()
            }
        })
    }

    /// Warning for stale paths a read-only checkout reports, naming up to three.
    pub fn stale_warning(&self) -> Option<String> {
        let Self::Stale(paths) = self else {
            return None;
        };
        Some(format!(
            "warning: gcode index is stale for {} path(s) this checkout cannot refresh \
             ({}); results for them may be out of date",
            paths.len(),
            summarize_paths(paths)
        ))
    }
}

/// The first three stale paths and a count of the rest, for one warning line.
pub(crate) fn summarize_paths(paths: &[String]) -> String {
    let shown = paths
        .iter()
        .take(3)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(3) {
        0 => shown,
        count => format!("{shown}, +{count} more"),
    }
}

/// The stale paths in scope after a freshness pass, handed to grep so it does not walk
/// the checkout again. `stale` is `None` when the pass does not know that set; grep then
/// computes it itself.
pub(crate) struct ReadFreshness {
    pub(crate) status: FreshnessStatus,
    pub(crate) stale: Option<Vec<String>>,
}

pub fn ensure_fresh(ctx: &Context, scope: FreshnessScope) -> anyhow::Result<FreshnessStatus> {
    Ok(ensure_read_fresh(ctx, scope)?.status)
}

pub(crate) fn ensure_read_fresh(
    ctx: &Context,
    scope: FreshnessScope,
) -> anyhow::Result<ReadFreshness> {
    if std::env::var_os(INFLIGHT_ENV).is_some() {
        return Ok(ReadFreshness {
            status: FreshnessStatus::Checked,
            stale: None,
        });
    }

    // Read-only parent and sibling scopes must never attempt index writes, and
    // must not serve rows the worktree has moved past without saying so.
    if !ctx.can_refresh_index()? {
        let mut conn = db::connect_readonly(&ctx.database_url)?;
        let files = match &scope {
            FreshnessScope::Project | FreshnessScope::ProjectRead => None,
            FreshnessScope::Files(paths) => Some(paths.as_slice()),
        };
        let stale = stale_served_paths(&mut conn, ctx, files)?;
        let known = Some(stale.clone());
        let status = if stale.is_empty() {
            FreshnessStatus::Checked
        } else {
            FreshnessStatus::Stale(stale)
        };
        return Ok(ReadFreshness {
            status,
            stale: known,
        });
    }

    let status = match scope {
        FreshnessScope::ProjectRead => return project_read_freshness(ctx),
        FreshnessScope::Project => project_freshness(ctx)?,
        FreshnessScope::Files(paths) => files_freshness(ctx, &paths)?,
    };
    // A completed refresh leaves nothing stale in scope, and a busy refresh lock serves the
    // index as it stands. A degraded refresh may have stopped before changing rows, so its
    // stale set stays unknown.
    let stale = matches!(
        status,
        FreshnessStatus::Checked | FreshnessStatus::SkippedBusy(_)
    )
    .then(Vec::new);
    Ok(ReadFreshness { status, stale })
}

/// Whole-project freshness for a read lane. One walk of the checkout decides the
/// pre-gate, the budget, and the stale set grep reads, so a read never walks the
/// checkout more than once for freshness.
fn project_read_freshness(ctx: &Context) -> anyhow::Result<ReadFreshness> {
    let mut conn = db::connect_readonly(&ctx.database_url)?;
    let (served_rows, stale) = scan_served(&mut conn, ctx, None)?;
    drop(conn);
    if stale.is_empty() {
        return Ok(ReadFreshness {
            status: FreshnessStatus::Checked,
            stale: Some(Vec::new()),
        });
    }
    // Primary checkouts with no served rows still get their first build. A cold
    // overlay can be a whole worktree with no pins, so it shares the read cap.
    let overlay = matches!(ctx.index_scope, ProjectIndexScope::Overlay { .. });
    if (overlay || served_rows > 0) && stale.len() > FOREGROUND_STALE_BUDGET {
        return Ok(ReadFreshness {
            status: FreshnessStatus::Deferred(stale.len()),
            stale: Some(stale),
        });
    }
    let deadline = Instant::now() + FOREGROUND_REFRESH_DEADLINE;
    let status = match refresh_project(ctx, Some(deadline), &stale)? {
        FreshnessStatus::Checked if Instant::now() >= deadline => {
            FreshnessStatus::Deferred(stale.len())
        }
        status => status,
    };
    // A completed refresh leaves nothing for grep to read live. A degraded refresh
    // may have stopped before changing rows, and one cut by the deadline left some
    // unrefreshed, so the stale set stands.
    let stale = match status {
        FreshnessStatus::Degraded(_) | FreshnessStatus::Deferred(_) => stale,
        _ => Vec::new(),
    };
    Ok(ReadFreshness {
        status,
        stale: Some(stale),
    })
}

/// Whole-project freshness for `Project` scope: the lock-free pre-gate, then the
/// locked reconcile.
fn project_freshness(ctx: &Context) -> anyhow::Result<FreshnessStatus> {
    // Lock-free pre-gate: if nothing on disk is newer than the recorded index and
    // nothing was deleted, skip the advisory lock and the full re-hash entirely (no
    // "refresh already running" warning).
    if !project_needs_refresh(ctx)? {
        return Ok(FreshnessStatus::Checked);
    }
    refresh_project(ctx, None, &[])
}

fn refresh_project(
    ctx: &Context,
    deadline: Option<Instant>,
    stale_paths: &[String],
) -> anyhow::Result<FreshnessStatus> {
    let _guard = FreshnessGuard::enter();
    let result =
        index_lock::with_project_lock(ctx, IndexLockPolicy::brief_freshness_try(), || {
            Ok(refresh_files(
                ctx,
                Vec::new(),
                api::IndexOptions {
                    deadline,
                    overlay_stale_paths: stale_paths,
                    overlay_preparation_budget: deadline.map(|_| FOREGROUND_STALE_BUDGET),
                    ..api::IndexOptions::default()
                },
            )
            .map_err(|error| degraded_detail(&error)))
        })?;
    Ok(freshness_from_lock(result))
}

/// Explicit-file freshness. A read skips the lock and the refresh when every requested
/// file matches the version the checkout serves for it, so no other file's refresh
/// can certify it.
fn files_freshness(ctx: &Context, paths: &[PathBuf]) -> anyhow::Result<FreshnessStatus> {
    let Some(conn) = changed_files_connection(ctx, paths)? else {
        return Ok(FreshnessStatus::Checked);
    };
    let _guard = FreshnessGuard::enter();
    let policy = IndexLockPolicy::brief_freshness_try();
    let locks = index_lock::lock_project_files_on(ctx, paths, policy, || Ok(conn))?;
    if locks.acquired_files.is_empty() {
        return Ok(FreshnessStatus::SkippedBusy(None));
    }
    match refresh_files(
        ctx,
        locks.acquired_files.clone(),
        api::IndexOptions::default(),
    ) {
        Ok(status) if locks.busy_files.is_empty() => Ok(status),
        Ok(_) => Ok(FreshnessStatus::SkippedBusy(None)),
        Err(error) => Ok(FreshnessStatus::Degraded(degraded_detail(&error))),
    }
}

/// Paths a checkout must report as not current: visible rows whose
/// served bytes differ from the worktree, served paths that are gone, and
/// indexable files no row serves. `files` narrows the check to the requested
/// paths; `None` checks the whole checkout. Runs for writable checkouts too: a
/// refresh skipped on a busy lock or degraded by an error leaves served rows the
/// worktree has moved past, and only the disk comparison can report that.
pub(crate) fn stale_served_paths(
    conn: &mut postgres::Client,
    ctx: &Context,
    files: Option<&[PathBuf]>,
) -> anyhow::Result<Vec<String>> {
    Ok(scan_served(conn, ctx, files)?.1)
}

/// The number of rows the checkout serves, and the stale paths against them.
fn scan_served(
    conn: &mut postgres::Client,
    ctx: &Context,
    files: Option<&[PathBuf]>,
) -> anyhow::Result<(usize, Vec<String>)> {
    let served: HashMap<String, String> = visibility::visible_tree(conn, ctx)?
        .into_iter()
        .map(|file| (file.file_path, file.content_hash))
        .collect();
    let served_rows = served.len();
    let excludes = &ctx.indexing.extra_excludes;
    let mut stale = match files {
        None => {
            let machine_id = db::id_param(&ctx.machine_id)?;
            let last_indexed_at = project_last_indexed_at(conn, &machine_id, &ctx.project_id)?;
            let options = crate::index::walker::DiscoveryOptions {
                respect_gitignore: ctx.indexing.respect_gitignore,
            };
            api::stale_paths(
                &ctx.project_root,
                last_indexed_at,
                &served,
                excludes,
                options,
            )
        }
        Some(files) => files
            .iter()
            .map(|path| crate::index::normalize_storage_path(path))
            .filter(|file| {
                api::explicit_file_changed(
                    &ctx.project_root,
                    file,
                    served.get(file).map(String::as_str),
                    excludes,
                    crate::index::walker::DiscoveryOptions {
                        respect_gitignore: ctx.indexing.respect_gitignore,
                    },
                )
            })
            .collect(),
    };
    stale.sort();
    stale.dedup();
    Ok((served_rows, stale))
}

/// Degraded detail for a failed refresh. A hub failure's `postgres::Error`
/// displays only "db error"; the SQL cause (an RLS denial, say) is its source.
fn degraded_detail(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

/// Runs the freshness index pass under the caller's lock, then retires the graph versions of the
/// overlay paths the pass deselected. No later index run sees such a path, because its selector
/// is gone, so this is the only point that can retire it. A retire failure degrades the read.
fn refresh_files(
    ctx: &Context,
    explicit_files: Vec<PathBuf>,
    options: api::IndexOptions<'_>,
) -> anyhow::Result<FreshnessStatus> {
    let scanned_stale_count = options.overlay_stale_paths.len();
    let outcome = api::index_files_for_freshness(
        api::IndexRequest {
            project_root: ctx.project_root.clone(),
            path_filter: None,
            explicit_files,
            full: false,
            require_cpp_semantics: false,
            sync_projections: false,
        },
        ctx,
        options,
    )?;
    if outcome.overlay_preparation_deferred {
        return Ok(FreshnessStatus::Deferred(scanned_stale_count));
    }
    retire::retire_overlay_paths(
        ctx,
        &outcome.deselected_paths,
        db::connect_freshness_readwrite,
    )
    .map_err(retire_failure_detail)?;
    Ok(FreshnessStatus::Checked)
}

/// The degraded detail a read reports for a failed retirement of the paths its refresh
/// deselected. A failure that reached no path names the deselected paths as a whole.
fn retire_failure_detail(failure: retire::RetireFailure) -> anyhow::Error {
    match failure.file_path {
        Some(path) => anyhow::anyhow!(
            "retire the graph versions of deselected {path}: {}",
            failure.message
        ),
        None => anyhow::anyhow!(
            "retire the graph versions of the deselected paths: {}",
            failure.message
        ),
    }
}

fn freshness_from_lock(
    result: IndexLockResult<Result<FreshnessStatus, String>>,
) -> FreshnessStatus {
    match result {
        IndexLockResult::Acquired(Ok(status)) => status,
        IndexLockResult::Acquired(Err(message)) => FreshnessStatus::Degraded(message),
        IndexLockResult::Busy(holder) => FreshnessStatus::SkippedBusy(holder),
    }
}

/// Read-only pre-gate for whole-project freshness.
///
/// Returns `true` when the project must be reconciled under the advisory lock —
/// because it has never been indexed or because the on-disk tree changed since
/// `last_indexed_at` — and `false` when the recorded index is already current
/// and the lock (plus the full re-hash) can be skipped. Reads only; needs the
/// hub exactly like the existing refresh path, and propagates a hub error the
/// same way (`--allow-stale` still bypasses it upstream).
fn project_needs_refresh(ctx: &Context) -> anyhow::Result<bool> {
    let mut conn = db::connect_readonly(&ctx.database_url)?;
    let machine_id = db::id_param(&ctx.machine_id)?;

    // Never indexed (or no recorded timestamp): do not gate; let the existing
    // refresh path build the first index.
    let Some(last_indexed_at) = project_last_indexed_at(&mut conn, &machine_id, &ctx.project_id)?
    else {
        return Ok(true);
    };

    let indexed_paths = match &ctx.index_scope {
        ProjectIndexScope::Single => {
            db::list_indexed_file_paths(&mut conn, &ctx.project_id, &ctx.machine_id)?
        }
        ProjectIndexScope::Overlay { .. } => {
            // Overlay rows plus the pins they do not shadow. The parent's index
            // time does not change what the overlay serves, so it does not gate
            // freshness. Tombstoned paths drop out: a file deleted in the
            // worktree is known-absent, and one that reappears reads as new.
            visibility::visible_tree(&mut conn, ctx)?
                .into_iter()
                .map(|file| file.file_path)
                .collect()
        }
    };
    drop(conn);

    Ok(api::project_changed_since(
        &ctx.project_root,
        last_indexed_at,
        &indexed_paths,
        &ctx.indexing.extra_excludes,
        crate::index::walker::DiscoveryOptions {
            respect_gitignore: ctx.indexing.respect_gitignore,
        },
    ))
}

fn project_last_indexed_at(
    conn: &mut postgres::Client,
    machine_id: &uuid::Uuid,
    project_id: &str,
) -> anyhow::Result<Option<SystemTime>> {
    let row = conn.query_opt(
        "SELECT last_indexed_at
         FROM code_indexed_project_states
         WHERE machine_id = $1 AND project_id = $2",
        &[machine_id, &db::id_param(project_id)?],
    )?;
    match row {
        Some(row) => Ok(row.try_get::<_, Option<SystemTime>>(0)?),
        None => Ok(None),
    }
}

/// Read-only gate for explicit files. Each requested file is judged on its own
/// content: the copy on disk must match the version the checkout serves for it, so
/// no other file's refresh can certify it. When one does not match, returns the
/// read-only connection it checked on, for the caller's locks.
fn changed_files_connection(
    ctx: &Context,
    paths: &[PathBuf],
) -> anyhow::Result<Option<postgres::Client>> {
    if paths.is_empty() {
        return Ok(None);
    }
    let mut conn = db::connect_readonly(&ctx.database_url)?;
    for path in paths {
        let file = crate::index::normalize_storage_path(path);
        let served = served_content_hash(&mut conn, ctx, &file)?;
        if api::explicit_file_changed(
            &ctx.project_root,
            &file,
            served.as_deref(),
            &ctx.indexing.extra_excludes,
            crate::index::walker::DiscoveryOptions {
                respect_gitignore: ctx.indexing.respect_gitignore,
            },
        ) {
            return Ok(Some(conn));
        }
    }
    Ok(None)
}

/// Content hash of the version the checkout serves for `file_path`: its own row,
/// else, in an overlay, the pin it does not shadow. `None` when it serves no file there.
fn served_content_hash(
    conn: &mut postgres::Client,
    ctx: &Context,
    file_path: &str,
) -> anyhow::Result<Option<String>> {
    let Some(machine_id) = visibility::machine_uuid_or_invisible(&ctx.machine_id) else {
        return Ok(None);
    };
    let Some(project_id) = visibility::project_uuid_or_invisible(visibility::scope_project_id(ctx))
    else {
        return Ok(None);
    };
    // The selectors visibility reads: the checkout's own rows, then an overlay's pins
    // for paths it does not shadow. Parent rows never serve.
    let include_pins = matches!(ctx.index_scope, ProjectIndexScope::Overlay { .. });
    let selectors = visibility::file_selectors_sql("$1", "$2", include_pins);
    let row = conn.query_opt(
        &format!(
            "SELECT served.content_hash
             FROM ({selectors}) AS served
             WHERE served.file_path = $3
             LIMIT 1"
        ),
        &[&machine_id, &project_id, &file_path],
    )?;
    Ok(row.map(|row| row.try_get::<_, String>(0)).transpose()?)
}

pub fn ensure_symbol_fresh(ctx: &Context, id: &str) -> anyhow::Result<FreshnessStatus> {
    if std::env::var_os(INFLIGHT_ENV).is_some() {
        return Ok(FreshnessStatus::Checked);
    }

    let mut conn = db::connect_readonly(&ctx.database_url)?;
    let sym = visibility::visible_symbol_by_id(&mut conn, ctx, id)?;
    drop(conn);

    let Some(sym) = sym else {
        return Ok(FreshnessStatus::Checked);
    };

    if symbol_slice_is_current(ctx, &sym) {
        return Ok(FreshnessStatus::Checked);
    }

    ensure_fresh(
        ctx,
        FreshnessScope::Files(vec![PathBuf::from(&sym.file_path)]),
    )
}

fn symbol_slice_is_current(ctx: &Context, sym: &Symbol) -> bool {
    if sym.content_hash.is_empty() {
        return false;
    }

    let file_path = ctx.project_root.join(&sym.file_path);
    let source = match std::fs::read(file_path) {
        Ok(source) => source,
        Err(_) => return false,
    };

    hasher::symbol_content_hash(&source, sym.byte_start, sym.byte_end)
        .map(|hash| hash == sym.content_hash)
        .unwrap_or(false)
}

struct FreshnessGuard;

impl FreshnessGuard {
    fn enter() -> Self {
        // SAFETY: gcode runs freshness indexing synchronously in this CLI process
        // and restores the variable before returning to command dispatch.
        unsafe { std::env::set_var(INFLIGHT_ENV, "1") };
        Self
    }
}

impl Drop for FreshnessGuard {
    fn drop(&mut self) {
        // SAFETY: see FreshnessGuard::enter.
        unsafe { std::env::remove_var(INFLIGHT_ENV) };
    }
}

#[cfg(test)]
#[path = "freshness/bounded_refresh_tests.rs"]
mod bounded_refresh_tests;

#[cfg(test)]
#[path = "freshness/tests.rs"]
mod tests;
