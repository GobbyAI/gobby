//! The domain contract for registering a local cwd-marker checkout, ported from Python's
//! `hooks/project_checkout_ingress.py` with the checkout-root validation of
//! `utils/checkout_root.py` and the marker refresh of `utils/project_init.py`.

use std::fmt::{Display, Write as _};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use gobby_core::durable_file::{durable_replace, exclusive_file_lock};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::checkout_files::CHECKOUT_FREE;

pub struct CwdMarkerCheckout<'a> {
    pub machine_id: Uuid,
    pub project_id: &'a str,
    pub project_path: &'a str,
    pub name: Option<&'a str>,
}

/// Local authority and host state, supplied by the production composition owner.
pub struct RegistrationContext<'a> {
    pub local_machine_id: Option<Uuid>,
    pub local_session_id: Option<Uuid>,
    pub gobby_home: &'a Path,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutRegistrationError {
    SoftDeleted(String),
    MissingMachineContext(String),
    MachineOwnershipMismatch(String),
    InvalidCheckoutRoot(String),
    MarkerMismatch(String),
    IsolatedAgentProjectPath(String),
    OverlayRejected(String),
    ProjectMissingAfterUpsert(String),
    Store(String),
}

impl From<TransactionError> for CheckoutRegistrationError {
    fn from(error: TransactionError) -> Self {
        store_error(error)
    }
}

fn store_error(error: impl Display) -> CheckoutRegistrationError {
    CheckoutRegistrationError::Store(error.to_string())
}

/// Synchronous filesystem observation runs on the blocking pool, off the async task.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CheckoutRegistrationError> {
    tokio::task::spawn_blocking(work).await.map_err(store_error)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistrationProject {
    pub name: String,
    pub deleted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockReason {
    IsolatedSession,
    IsolationPath,
    RegisteredOverlay,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutInsert {
    Registered,
    Conflict(PathBuf),
    RootTaken,
}

/// Persistence observations are injectable so repeated reads and failed upserts
/// can be tested deterministically, without a live hook or external process.
pub trait RegistrationStore: Sync {
    fn project(
        &self,
        id: Uuid,
    ) -> BoxFut<'_, Result<Option<RegistrationProject>, CheckoutRegistrationError>>;
    fn ensure_project<'a>(
        &'a self,
        id: Uuid,
        name: &'a str,
    ) -> BoxFut<'a, Result<(), CheckoutRegistrationError>>;
    fn block_reason<'a>(
        &'a self,
        context: &'a RegistrationContext<'a>,
        machine: Uuid,
        path: &'a Path,
    ) -> BoxFut<'a, Result<Option<BlockReason>, CheckoutRegistrationError>>;
    fn register<'a>(
        &'a self,
        machine: Uuid,
        id: Uuid,
        root: &'a Path,
    ) -> BoxFut<'a, Result<CheckoutInsert, CheckoutRegistrationError>>;
}

/// The production cargo-target helper is a later binding; this domain owns the
/// decision to invoke it and the warning text, not its implementation.
pub trait RegistrationEffects: Sync {
    fn link_cargo_target(&self, root: &Path, project_id: &str);
    fn warn(&self, message: &str);
}

/// Python's `_ISOLATION_PATH_MESSAGE` (`utils/checkout_root.py:23-26`).
const ISOLATION_PATH_MESSAGE: &str = "project repo_path cannot be changed from an isolated agent session or to an isolation path (registered or under the worktrees/clones roots)";

/// Return whether the local marker checkout may be indexed. The id is used stripped, and the
/// marker's id is compared stripped (coordinator ruling b7fdfa9b).
pub async fn register_cwd_marker_checkout(
    store: &dyn RegistrationStore,
    context: &RegistrationContext<'_>,
    checkout: CwdMarkerCheckout<'_>,
    effects: &dyn RegistrationEffects,
) -> Result<bool, CheckoutRegistrationError> {
    let project_id = checkout.project_id.trim();
    if CHECKOUT_FREE.contains(&project_id) {
        return Ok(false);
    }
    let cwd = checkout.project_path;
    if cwd.is_empty() {
        return Ok(false);
    }
    // Python's `get` answers None for an id that is not a UUID.
    let id = Uuid::parse_str(project_id).ok();
    let existing = match id {
        Some(id) => store.project(id).await?,
        None => None,
    };
    if existing.as_ref().is_some_and(|project| project.deleted) {
        return Err(soft_deleted(project_id));
    }
    let machine = local_machine(context, checkout.machine_id, project_id)?;
    let path = Path::new(cwd);
    if store.block_reason(context, machine, path).await?.is_some() {
        // Overlay, isolation, and worktree cwds carry a tracked marker: registration is
        // refused and the marker is left untouched.
        return Ok(true);
    }
    let root = validate_checkout_root(store, context, machine, cwd, project_id).await?;
    // Python's upsert fails in PostgreSQL on an id that is not a UUID; no project row can
    // exist for one.
    let id =
        id.ok_or_else(|| store_error(format_args!("project id {project_id} is not a UUID")))?;
    let project = match existing {
        Some(project) => project,
        None => {
            let name = checkout
                .name
                .filter(|name| !name.is_empty())
                .unwrap_or("unknown");
            store.ensure_project(id, name).await?;
            let Some(project) = store.project(id).await? else {
                return Err(CheckoutRegistrationError::ProjectMissingAfterUpsert(
                    format!("Project {project_id} not found after ID-targeted upsert"),
                ));
            };
            if project.deleted {
                return Err(soft_deleted(project_id));
            }
            project
        }
    };
    let failure = match store.register(machine, id, &root).await? {
        CheckoutInsert::Registered => None,
        CheckoutInsert::Conflict(existing) => Some(format!(
            "checkout for machine {machine} project {project_id} is already {}",
            existing.display()
        )),
        CheckoutInsert::RootTaken => Some(format!(
            "root {} is already owned on machine {machine}",
            root.display()
        )),
    };
    if let Some(failure) = failure {
        // A second clone of a registered project, or a root owned by another project, must
        // not break every hook in that clone: the session still starts and the operator
        // rebinds explicitly.
        let git = root.join(".git");
        let has_git = blocking(move || git.exists()).await?;
        let name = &project.name;
        let shown = root.display();
        effects.warn(&if has_git {
            format!(
                "Checkout for project {name} was not registered at {shown}: {failure}. Rebind explicitly with `gobby projects rebind {name} {shown}`."
            )
        } else {
            format!(
                "Unregistered copy for project {name} at {shown} has no .git and is being ignored for code indexing: {failure}."
            )
        });
        return Ok(false);
    }
    effects.link_cargo_target(&root, project_id);
    if checkout.name.unwrap_or("") != project.name {
        refresh_stale_marker(cwd, id, &project.name, effects).await;
    }
    Ok(true)
}

fn soft_deleted(project_id: &str) -> CheckoutRegistrationError {
    CheckoutRegistrationError::SoftDeleted(format!(
        "project {project_id} is soft-deleted; hook ingress does not restore"
    ))
}

/// Python's `require_local_machine_id` given the claimed machine
/// (`workspace_machine_scope.py:54-69`): no local id is missing context, and a claimed id that
/// is not the local one is a foreign-owner refusal.
fn local_machine(
    context: &RegistrationContext<'_>,
    claimed: Uuid,
    project_id: &str,
) -> Result<Uuid, CheckoutRegistrationError> {
    let Some(current) = context.local_machine_id else {
        return Err(CheckoutRegistrationError::MissingMachineContext(
            "Local machine ID is unavailable".into(),
        ));
    };
    if claimed != current {
        return Err(CheckoutRegistrationError::MachineOwnershipMismatch(
            format!(
                "Project_checkout {project_id} belongs to machine {claimed}, not current machine {current}"
            ),
        ));
    }
    Ok(current)
}

/// Python's `validate_checkout_root`: the path's shape, then the session, isolation and
/// overlay refusals, then the marker. Answers the canonical root.
async fn validate_checkout_root(
    store: &dyn RegistrationStore,
    context: &RegistrationContext<'_>,
    machine: Uuid,
    candidate: &str,
    expected_marker_id: &str,
) -> Result<PathBuf, CheckoutRegistrationError> {
    let invalid = || {
        CheckoutRegistrationError::InvalidCheckoutRoot(format!(
            "checkout root {} is not a platform-local normalized absolute path",
            python_repr(candidate)
        ))
    };
    let path = Path::new(candidate);
    if candidate.starts_with('~') || !path.is_absolute() || !is_normalized(candidate) {
        return Err(invalid());
    }
    let owned = path.to_path_buf();
    if !blocking(move || owned.is_dir()).await? {
        return Err(invalid());
    }
    match store.block_reason(context, machine, path).await? {
        Some(BlockReason::IsolatedSession | BlockReason::IsolationPath) => {
            return Err(CheckoutRegistrationError::IsolatedAgentProjectPath(
                ISOLATION_PATH_MESSAGE.into(),
            ));
        }
        Some(BlockReason::RegisteredOverlay) => {
            return Err(CheckoutRegistrationError::OverlayRejected(format!(
                "root {candidate} is a registered overlay on machine {machine}"
            )));
        }
        None => {}
    }
    let (owned, expected) = (path.to_path_buf(), expected_marker_id.to_owned());
    let (root, matches) = blocking(move || {
        let root = fs::canonicalize(&owned)?;
        // A root that is not UTF-8 is refused before its marker is read.
        let matches = root.to_str().is_some()
            && marker_context(&root).is_some_and(|marker| marker_id_matches(&marker, &expected));
        Ok::<_, io::Error>((root, matches))
    })
    .await?
    .map_err(store_error)?;
    if root.to_str().is_none() {
        return Err(invalid());
    }
    if !matches {
        return Err(CheckoutRegistrationError::MarkerMismatch(format!(
            "marker at {} does not match project {expected_marker_id}",
            root.display()
        )));
    }
    Ok(root)
}

/// Python's `get_project_context` for an explicit path: the nearest `.gobby/project.json` at
/// or above `start`, as an object.
fn marker_context(start: &Path) -> Option<Map<String, Value>> {
    let file = start
        .ancestors()
        .map(marker_path)
        .find(|file| file.exists())?;
    let read = fs::read(&file)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(|e| e.to_string()));
    match read {
        Ok(Value::Object(marker)) => Some(marker),
        Ok(_) => {
            log::warn!("Failed to read project context: project.json is not an object");
            None
        }
        Err(error) => {
            log::warn!("Failed to read project context: {error}");
            None
        }
    }
}

fn marker_path(root: &Path) -> PathBuf {
    root.join(".gobby").join("project.json")
}

fn marker_id_matches(marker: &Map<String, Value>, expected: &str) -> bool {
    matches!(marker.get("id"), Some(Value::String(id)) if id.trim() == expected)
}

/// Python's `_refresh_stale_marker`: rewrite only the marker's name, refusing a marker whose
/// id no longer matches. Neither outcome fails the registration.
async fn refresh_stale_marker(cwd: &str, id: Uuid, name: &str, effects: &dyn RegistrationEffects) {
    let (root, owned_name) = (PathBuf::from(cwd), name.to_owned());
    let outcome = tokio::task::spawn_blocking(move || {
        refresh_marker_expected_id(&root, &id.to_string(), &owned_name)
    })
    .await
    .unwrap_or_else(|error| Err(Refresh::Io(io::Error::other(error.to_string()))));
    match outcome {
        Ok(()) => {}
        Err(Refresh::Mismatch) => effects.warn(&format!("Refused stale marker refresh at {cwd}")),
        Err(Refresh::Io(error)) => {
            effects.warn(&format!("Could not refresh stale marker at {cwd}: {error}"));
        }
    }
}

enum Refresh {
    Mismatch,
    Io(io::Error),
}

impl From<io::Error> for Refresh {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Python's `refresh_marker_expected_id`: under the marker's sidecar lock, replace it with the
/// same object carrying the new name, written as `json.dump(indent=2)` plus a newline at 0600.
fn refresh_marker_expected_id(root: &Path, expected: &str, name: &str) -> Result<(), Refresh> {
    let file = marker_path(root);
    let mut payload = read_marker_file(&file)
        .filter(|marker| marker_id_matches(marker, expected))
        .ok_or(Refresh::Mismatch)?;
    payload.insert("name".into(), Value::String(name.to_owned()));
    let mut bytes = serde_json::to_vec_pretty(&payload).map_err(io::Error::other)?;
    bytes.push(b'\n');
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let _lock = exclusive_file_lock(&file)?;
    if !read_marker_file(&file).is_some_and(|marker| marker_id_matches(&marker, expected)) {
        return Err(Refresh::Mismatch);
    }
    durable_replace(&file, &bytes, 0o600)?;
    Ok(())
}

fn read_marker_file(file: &Path) -> Option<Map<String, Value>> {
    match serde_json::from_slice(&fs::read(file).ok()?).ok()? {
        Value::Object(marker) => Some(marker),
        _ => None,
    }
}

/// `os.path.normpath(path) == path` for an absolute POSIX path: no empty, `.` or `..`
/// component and no trailing slash, except the root and POSIX's two leading slashes.
#[cfg(unix)]
fn is_normalized(path: &str) -> bool {
    let rest = match path.strip_prefix("//") {
        Some(rest) if !rest.starts_with('/') => rest,
        _ => path.strip_prefix('/').unwrap_or(path),
    };
    rest.is_empty() || rest.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Off unix the path's own components must rebuild it unchanged.
#[cfg(not(unix))]
fn is_normalized(path: &str) -> bool {
    let parts = Path::new(path).components();
    parts.clone().collect::<PathBuf>().as_os_str() == path
        && !parts
            .into_iter()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
}

/// Python's `repr` of a `str`: single quotes unless only a single quote appears.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch == quote => {
                out.push('\\');
                out.push(ch);
            }
            ch if ch.is_ascii_control() => {
                let _ = write!(out, "\\x{:02x}", u32::from(ch));
            }
            ch => out.push(ch),
        }
    }
    out.push(quote);
    out
}

/// Python's `Path.resolve(strict=False)`: symlinks resolved through the longest existing
/// prefix, the missing rest appended. A relative path resolves against the process directory.
fn resolve_lenient(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |dir| dir.join(path))
    };
    resolve_existing(&absolute)
}

fn resolve_existing(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    match (path.parent(), path.components().next_back()) {
        (Some(parent), Some(Component::Normal(name))) => resolve_existing(parent).join(name),
        (Some(parent), Some(Component::ParentDir)) => {
            let mut resolved = resolve_existing(parent);
            resolved.pop();
            resolved
        }
        _ => path.to_path_buf(),
    }
}

/// Python's `expanduser` of a leading `~` component: the home that holds the Gobby home.
fn expand_user(path: &Path, gobby_home: &Path) -> PathBuf {
    match (path.strip_prefix("~"), gobby_home.parent()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// The production persistence adapter: Python's `LocalProjectManager` and
/// `LocalProjectCheckoutManager` statements.
impl RegistrationStore for Arc<Pool> {
    fn project(
        &self,
        id: Uuid,
    ) -> BoxFut<'_, Result<Option<RegistrationProject>, CheckoutRegistrationError>> {
        Box::pin(async move {
            let row = self
                .transaction(None, async |tx| -> Result<_, CheckoutRegistrationError> {
                    Ok(tx
                        .query_opt(
                            "SELECT name, deleted_at IS NOT NULL FROM projects WHERE id = $1",
                            &[&id],
                        )
                        .await?)
                })
                .await?;
            row.map(|row| {
                Ok(RegistrationProject {
                    name: row.try_get(0).map_err(store_error)?,
                    deleted: row.try_get(1).map_err(store_error)?,
                })
            })
            .transpose()
        })
    }

    fn ensure_project<'a>(
        &'a self,
        id: Uuid,
        name: &'a str,
    ) -> BoxFut<'a, Result<(), CheckoutRegistrationError>> {
        Box::pin(async move {
            self.transaction(None, async |tx| -> Result<_, CheckoutRegistrationError> {
                tx.execute(
                    "INSERT INTO projects (id, name) VALUES ($1, $2)
                     ON CONFLICT (id) DO UPDATE SET updated_at = now()",
                    &[&id, &name],
                )
                .await?;
                Ok(())
            })
            .await
        })
    }

    /// Python's `_repo_path_write_is_blocked`: an isolated agent session, a path under the
    /// worktrees or clones root, or a registered worktree or clone path on this machine.
    fn block_reason<'a>(
        &'a self,
        context: &'a RegistrationContext<'a>,
        machine: Uuid,
        path: &'a Path,
    ) -> BoxFut<'a, Result<Option<BlockReason>, CheckoutRegistrationError>> {
        Box::pin(async move {
            let session = context.local_session_id;
            let (isolated, rows) = self
                .transaction(None, async |tx| -> Result<_, CheckoutRegistrationError> {
                    let isolated = match session {
                        Some(session) => tx
                            .query_opt(
                                "SELECT 1 FROM agent_runs WHERE child_session_id = $1
                                   AND (worktree_id IS NOT NULL OR clone_id IS NOT NULL)
                                 LIMIT 1",
                                &[&session],
                            )
                            .await?
                            .is_some(),
                        None => false,
                    };
                    let rows = tx
                        .query(
                            "SELECT worktree_path FROM worktrees WHERE machine_id = $1
                             UNION ALL
                             SELECT clone_path FROM clones WHERE machine_id = $1",
                            &[&machine],
                        )
                        .await?;
                    Ok((isolated, rows))
                })
                .await?;
            if isolated {
                return Ok(Some(BlockReason::IsolatedSession));
            }
            let registered = rows
                .iter()
                .map(|row| row.try_get::<_, String>(0))
                .collect::<Result<Vec<_>, _>>()
                .map_err(store_error)?;
            let (home, path) = (context.gobby_home.to_path_buf(), path.to_path_buf());
            blocking(move || {
                let canonical = resolve_lenient(&expand_user(&path, &home));
                if ["worktrees", "clones"]
                    .iter()
                    .any(|name| canonical.starts_with(resolve_lenient(&home.join(name))))
                {
                    return Some(BlockReason::IsolationPath);
                }
                registered
                    .iter()
                    .any(|registered| {
                        registered.as_str() == path.as_os_str()
                            || resolve_lenient(&expand_user(Path::new(registered), &home))
                                == canonical
                    })
                    .then_some(BlockReason::RegisteredOverlay)
            })
            .await
        })
    }

    /// Python's `register`: refuse a registered overlay root, insert, or classify the row
    /// already there. A same-root row is registered; another root for this project is a
    /// conflict; a root another project owns is taken.
    fn register<'a>(
        &'a self,
        machine: Uuid,
        id: Uuid,
        root: &'a Path,
    ) -> BoxFut<'a, Result<CheckoutInsert, CheckoutRegistrationError>> {
        Box::pin(async move {
            let root = root.to_string_lossy().into_owned();
            self.transaction(None, async |tx| -> Result<_, CheckoutRegistrationError> {
                let overlay = tx
                    .query_opt(
                        "SELECT 1 FROM worktrees WHERE machine_id = $1 AND worktree_path = $2
                         UNION ALL
                         SELECT 1 FROM clones WHERE machine_id = $1 AND clone_path = $2
                         LIMIT 1",
                        &[&machine, &root],
                    )
                    .await?;
                if overlay.is_some() {
                    return Err(CheckoutRegistrationError::OverlayRejected(format!(
                        "root {root} is a registered overlay on machine {machine}"
                    )));
                }
                let inserted = tx
                    .query_opt(
                        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                         VALUES ($1, $2, $3)
                         ON CONFLICT DO NOTHING
                         RETURNING root_path",
                        &[&machine, &id, &root],
                    )
                    .await?;
                if inserted.is_some() {
                    return Ok(CheckoutInsert::Registered);
                }
                let existing = tx
                    .query_opt(
                        "SELECT root_path FROM project_checkouts
                         WHERE machine_id = $1 AND project_id = $2
                         FOR UPDATE",
                        &[&machine, &id],
                    )
                    .await?
                    .map(|row| row.try_get::<_, String>(0))
                    .transpose()
                    .map_err(store_error)?;
                Ok(match existing {
                    Some(existing) if existing == root => CheckoutInsert::Registered,
                    Some(existing) => CheckoutInsert::Conflict(PathBuf::from(existing)),
                    None => CheckoutInsert::RootTaken,
                })
            })
            .await
        })
    }
}
