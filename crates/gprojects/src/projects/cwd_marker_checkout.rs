//! The domain contract for registering a local cwd-marker checkout, ported from Python's
//! `hooks/project_checkout_ingress.py` with the checkout-root validation of
//! `utils/checkout_root.py` and the marker refresh of `utils/project_init.py`.

use std::fmt::{Display, Write as _};
use std::fs;
#[cfg(unix)]
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::project_fence::{ProjectFenceError, ProjectWriteFence};
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT, MetadataRefusal};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::checkout_files::CHECKOUT_FREE;

#[cfg(unix)]
use super::initialize::{checkout_is_current, open_checkout};
use super::repository::{CheckoutWrite, write_checkout};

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

impl From<ProjectFenceError> for CheckoutRegistrationError {
    fn from(error: ProjectFenceError) -> Self {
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
    let checkout_root = validate_checkout_root_with(
        store,
        context,
        machine,
        cwd,
        project_id,
        ValidatedCheckout::select,
    )
    .await?;
    let root = &checkout_root.root;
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
    let failure = match store.register(machine, id, root).await? {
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
    effects.link_cargo_target(root, project_id);
    if checkout.name.unwrap_or("") != project.name {
        refresh_stale_marker(checkout_root, cwd, id, &project.name, effects).await;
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
pub(super) async fn validate_checkout_root(
    store: &dyn RegistrationStore,
    context: &RegistrationContext<'_>,
    machine: Uuid,
    candidate: &str,
    expected_marker_id: &str,
) -> Result<PathBuf, CheckoutRegistrationError> {
    validate_checkout_root_with(
        store,
        context,
        machine,
        candidate,
        expected_marker_id,
        |root, expected| {
            let matches = marker_matches_at(&root, expected);
            Ok((root, matches))
        },
    )
    .await
}

async fn validate_checkout_root_with<T: AsRef<Path> + Send + 'static>(
    store: &dyn RegistrationStore,
    context: &RegistrationContext<'_>,
    machine: Uuid,
    candidate: &str,
    expected_marker_id: &str,
    select: fn(PathBuf, &str) -> io::Result<(T, bool)>,
) -> Result<T, CheckoutRegistrationError> {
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
    let selected = blocking(move || {
        let root = fs::canonicalize(&owned)?;
        // A root that is not UTF-8 is refused before its marker is read.
        if root.to_str().is_none() {
            return Ok(None);
        }
        select(root, &expected).map(Some)
    })
    .await?
    .map_err(store_error)?;
    let Some((root, matches)) = selected else {
        return Err(invalid());
    };
    if !matches {
        return Err(CheckoutRegistrationError::MarkerMismatch(format!(
            "marker at {} does not match project {expected_marker_id}",
            root.as_ref().display()
        )));
    }
    Ok(root)
}

struct ValidatedCheckout {
    root: PathBuf,
    #[cfg(unix)]
    directory: File,
}

impl AsRef<Path> for ValidatedCheckout {
    fn as_ref(&self) -> &Path {
        &self.root
    }
}

impl ValidatedCheckout {
    fn select(root: PathBuf, expected: &str) -> io::Result<(Self, bool)> {
        #[cfg(unix)]
        let directory = open_checkout(&root)?;
        let matches = marker_matches_at(&root, expected);
        #[cfg(unix)]
        let matches = matches && checkout_is_current(&root, &directory)?;
        Ok((
            Self {
                root,
                #[cfg(unix)]
                directory,
            },
            matches,
        ))
    }
}

fn marker_matches_at(root: &Path, expected: &str) -> bool {
    marker_context(root).is_some_and(|marker| marker_id_matches(&marker, expected))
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
            tracing::warn!("Failed to read project context: project.json is not an object");
            None
        }
        Err(_) => {
            tracing::warn!(
                "Failed to read project context: project.json could not be read or parsed"
            );
            None
        }
    }
}

pub(super) fn marker_path(root: &Path) -> PathBuf {
    root.join(".gobby").join("project.json")
}

fn marker_id_matches(marker: &Map<String, Value>, expected: &str) -> bool {
    matches!(marker.get("id"), Some(Value::String(id)) if id.trim() == expected)
}

/// Python's `_refresh_stale_marker`: rewrite only the marker's name, refusing a marker whose
/// id no longer matches. Neither outcome fails the registration.
async fn refresh_stale_marker(
    checkout: ValidatedCheckout,
    cwd: &str,
    id: Uuid,
    name: &str,
    effects: &dyn RegistrationEffects,
) {
    let owned_name = name.to_owned();
    let outcome = tokio::task::spawn_blocking(move || {
        refresh_marker_expected_id(&checkout, &id.to_string(), &owned_name)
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

impl From<MetadataRefusal> for Refresh {
    fn from(error: MetadataRefusal) -> Self {
        match error {
            MetadataRefusal::Malformed
            | MetadataRefusal::NotObject
            | MetadataRefusal::Unreadable(io::ErrorKind::NotFound) => Self::Mismatch,
            _ => Self::Io(io::Error::other(format!("project metadata: {error:?}"))),
        }
    }
}

/// Change only the name on the matching marker read under the write guard.
#[cfg(unix)]
fn refresh_marker_expected_id(
    checkout: &ValidatedCheckout,
    expected: &str,
    name: &str,
) -> Result<(), Refresh> {
    if !checkout_is_current(&checkout.root, &checkout.directory)? {
        return Err(Refresh::Mismatch);
    }
    let guard = project_metadata::lock_in(&checkout.directory, &checkout.root, MAX_LOCK_WAIT)?;
    let mut payload = guard
        .read()?
        .filter(|marker| marker_id_matches(marker, expected))
        .ok_or(Refresh::Mismatch)?;
    payload.insert("name".into(), Value::String(name.to_owned()));
    if !checkout_is_current(&checkout.root, &checkout.directory)?
        || !guard.is_current_in(&checkout.directory)?
    {
        return Err(Refresh::Mismatch);
    }
    guard.replace(&payload)?;
    Ok(())
}

#[cfg(windows)]
fn refresh_marker_expected_id(
    checkout: &ValidatedCheckout,
    expected: &str,
    _name: &str,
) -> Result<(), Refresh> {
    let guard = project_metadata::lock(&checkout.root, MAX_LOCK_WAIT)?;
    guard
        .read()?
        .filter(|marker| marker_id_matches(marker, expected))
        .ok_or(Refresh::Mismatch)?;
    // Registration carries a held checkout on Unix. Windows needs that binding before it writes.
    Err(io::Error::from(io::ErrorKind::Unsupported).into())
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn refresh_windows_refuses_without_rewriting_marker() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = ValidatedCheckout {
            root: fixture.path().canonicalize().unwrap(),
        };
        let id = Uuid::new_v4().to_string();
        let foreign_id = Uuid::new_v4().to_string();
        let path = marker_path(&checkout.root);
        let original = serde_json::to_vec(&serde_json::json!({
            "id": &id,
            "name": "Original",
        }))
        .unwrap();
        fs::create_dir_all(checkout.root.join(".gobby")).unwrap();
        fs::write(&path, &original).unwrap();

        assert!(matches!(
            refresh_marker_expected_id(&checkout, &foreign_id, "Updated"),
            Err(Refresh::Mismatch)
        ));
        assert_eq!(fs::read(&path).unwrap(), original);

        assert!(matches!(
            refresh_marker_expected_id(&checkout, &id, "Updated"),
            Err(Refresh::Io(error)) if error.kind() == io::ErrorKind::Unsupported
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn refresh_requires_the_selected_checkout_even_when_marker_ids_match() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().canonicalize().unwrap();
        let selected = path.join("selected");
        let other = path.join("other");
        let id = Uuid::new_v4().to_string();
        let marker = serde_json::json!({"id": id, "name": "Original"}).to_string();
        for root in [&selected, &other] {
            fs::create_dir_all(root.join(".gobby")).unwrap();
            fs::write(marker_path(root), &marker).unwrap();
        }
        let checkout = ValidatedCheckout {
            root: other.clone(),
            directory: open_checkout(&selected).unwrap(),
        };

        assert!(matches!(
            refresh_marker_expected_id(&checkout, &id, "Updated"),
            Err(Refresh::Mismatch)
        ));
        for root in [&selected, &other] {
            assert_eq!(fs::read_to_string(marker_path(root)).unwrap(), marker);
        }
    }
}

/// `os.path.normpath(path) == path` for an absolute POSIX path: no empty, `.` or `..`
/// component and no trailing slash, except the root and POSIX's two leading slashes.
#[cfg(unix)]
pub(super) fn is_normalized(path: &str) -> bool {
    let rest = match path.strip_prefix("//") {
        Some(rest) if !rest.starts_with('/') => rest,
        _ => path.strip_prefix('/').unwrap_or(path),
    };
    rest.is_empty() || rest.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Off unix the path's own components must rebuild it unchanged.
#[cfg(not(unix))]
pub(super) fn is_normalized(path: &str) -> bool {
    let parts = Path::new(path).components();
    parts.clone().collect::<PathBuf>().as_os_str() == path
        && !parts
            .into_iter()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
}

/// Python's `repr` of a `str`: single quotes unless only a single quote appears.
pub(super) fn python_repr(text: &str) -> String {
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
            let fence = ProjectWriteFence::new(Arc::clone(self));
            fence
                .shared_transaction(id, MAX_LOCK_WAIT, async |tx| {
                    let changed = tx
                        .execute(
                            "INSERT INTO projects (id, name) VALUES ($1, $2)
                         ON CONFLICT (id) DO UPDATE SET updated_at = now()
                         WHERE projects.deleted_at IS NULL",
                            &[&id, &name],
                        )
                        .await?;
                    if changed == 0 {
                        return Err(soft_deleted(&id.to_string()));
                    }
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
            let fence = ProjectWriteFence::new(Arc::clone(self));
            fence
                .shared_transaction(id, MAX_LOCK_WAIT, async |tx| {
                    let project = tx
                        .query_opt(
                            "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1 FOR UPDATE",
                            &[&id],
                        )
                        .await?
                        .ok_or_else(|| {
                            store_error(format_args!("Project {id} no longer exists"))
                        })?;
                    if project.try_get::<_, bool>(0).map_err(store_error)? {
                        return Err(soft_deleted(&id.to_string()));
                    }
                    Ok(match write_checkout(tx, machine, id, &root, false).await? {
                        CheckoutWrite::Inserted
                        | CheckoutWrite::Existing
                        | CheckoutWrite::Rebound => CheckoutInsert::Registered,
                        CheckoutWrite::OtherRoot(existing) => {
                            CheckoutInsert::Conflict(PathBuf::from(existing))
                        }
                        CheckoutWrite::RootTaken => CheckoutInsert::RootTaken,
                        CheckoutWrite::Overlay => {
                            return Err(CheckoutRegistrationError::OverlayRejected(format!(
                                "root {root} is a registered overlay on machine {machine}"
                            )));
                        }
                    })
                })
                .await
        })
    }
}
