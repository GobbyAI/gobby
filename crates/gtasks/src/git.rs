//! Checkout scope for task-scoped Git reads.
//!
//! Ports `resolve_task_repo_path` (`mcp_proxy/tools/task_repo_paths.py:39-437`) with the
//! checkout lookups in `storage/project_checkouts.py:291-427` and the machine check in
//! `storage/workspace_machine_scope.py:15-69`. A path is validated before any Git spawn.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

use gobby_core::postgres_pool::{Transaction, TransactionError};
use tokio_postgres::{Client, Error, Row};

/// `CHECKOUT_FREE_PROJECT_IDS` (`storage/projects.py:20-31`).
pub const CHECKOUT_FREE_PROJECT_IDS: [&str; 4] = [
    "00000000-0000-0000-0000-000000000000",
    "00000000-0000-0000-0000-000000000001",
    "00000000-0000-0000-0000-000000000002",
    "00000000-0000-0000-0000-000000060887",
];

const OUTSIDE_MESSAGE: &str = "project_path is outside the task project repo and registered \
                               task/ancestor worktree or clone paths";
const PROJECT_OUTSIDE_MESSAGE: &str = "project_path is not a registered project repository";

/// The caller-independent inputs that select a task's Git working directory.
#[derive(Debug, Clone, Copy)]
pub struct CheckoutScope<'a> {
    pub task_id: &'a str,
    /// The caller's project. The checkout is selected from the task's own project, as
    /// Python does for a task resolved by UUID.
    pub project_id: &'a str,
    /// This daemon's machine.
    pub current_machine: &'a str,
    /// The machine the caller's session runs on, when known.
    pub caller_machine: Option<&'a str>,
    /// An explicit `project_path` argument.
    pub project_path: Option<&'a str>,
}

/// A refused checkout. `Display` is Python's `str(exc)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoPathRefusal {
    /// `MachineOwnershipMismatchError`.
    MachineMismatch(String),
    /// `RepoPathValidationError`, `CheckoutNotFoundError` and the sentinel refusal.
    Path(String),
}

impl fmt::Display for RepoPathRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MachineMismatch(message) | Self::Path(message) => f.write_str(message),
        }
    }
}

type Refusable<T> = Result<Result<T, RepoPathRefusal>, Error>;

/// Return the validated, symlink-free working directory for `scope`.
pub async fn resolve_task_repo_path(
    client: &Client,
    scope: &CheckoutScope<'_>,
) -> Refusable<PathBuf> {
    let Some(row) = client
        .query_opt(
            "SELECT project_id::text FROM tasks WHERE id = $1::text::uuid",
            &[&scope.task_id],
        )
        .await?
    else {
        return Ok(Err(RepoPathRefusal::Path(format!(
            "Task {} not found",
            scope.task_id
        ))));
    };
    let project: String = row.try_get(0)?;
    let project_scope = ProjectCheckoutScope {
        project_id: &project,
        current_machine: scope.current_machine,
        caller_machine: scope.caller_machine,
        project_path: scope.project_path,
        any_registered_root: false,
    };
    resolve_checkout(client, Some(scope.task_id), &project_scope).await
}

/// The inputs that select a project's Git working directory for a project-scoped
/// operation (`resolve_project_repo_path`).
#[derive(Debug, Clone, Copy)]
pub struct ProjectCheckoutScope<'a> {
    pub project_id: &'a str,
    /// This daemon's machine.
    pub current_machine: &'a str,
    /// The machine the caller's session runs on, when known.
    pub caller_machine: Option<&'a str>,
    /// An explicit `project_path` argument.
    pub project_path: Option<&'a str>,
    /// Also accept an explicit path under any project's root on this machine
    /// (`_registered_project_roots`).
    pub any_registered_root: bool,
}

/// Return the validated, symlink-free working directory of `scope`'s project: its checkout
/// root on this machine, or an explicit path under that root, a registered overlay of it or,
/// when the scope allows it, any project's root on this machine.
pub async fn resolve_project_repo_path(
    client: &Client,
    scope: &ProjectCheckoutScope<'_>,
) -> Refusable<PathBuf> {
    resolve_checkout(client, None, scope).await
}

async fn resolve_checkout(
    client: &Client,
    task_id: Option<&str>,
    scope: &ProjectCheckoutScope<'_>,
) -> Refusable<PathBuf> {
    let project = scope.project_id;
    // `require_local_machine_id`: an explicit foreign caller machine is refused.
    if let Some(caller) = scope.caller_machine
        && caller != scope.current_machine
    {
        return Ok(Err(RepoPathRefusal::MachineMismatch(format!(
            "Project_checkout {project} belongs to machine {caller}, not current machine {}",
            scope.current_machine
        ))));
    }
    let machine = scope.current_machine;
    let Some(project_path) = scope.project_path.filter(|path| !path.is_empty()) else {
        let root = match require_root(client, project, machine).await? {
            Ok(root) => root,
            Err(error) => {
                return Ok(Err(RepoPathRefusal::Path(error.message(project, machine))));
            }
        };
        return Ok(
            resolve_existing_dir(&root, "project checkout root").map_err(RepoPathRefusal::Path)
        );
    };
    validated_explicit_path(client, task_id, scope, project_path).await
}

/// `_validated_explicit_path`.
async fn validated_explicit_path(
    client: &Client,
    task_id: Option<&str>,
    scope: &ProjectCheckoutScope<'_>,
    project_path: &str,
) -> Refusable<PathBuf> {
    let (project, machine) = (scope.project_id, scope.current_machine);
    let candidate = match resolve_existing_dir(project_path, "project_path") {
        Ok(candidate) => candidate,
        Err(message) => return Ok(Err(RepoPathRefusal::Path(message))),
    };
    let primary = match require_root(client, project, machine).await? {
        Ok(root) => Some(root),
        Err(RootError::NotFound) => None,
        Err(RootError::Sentinel(message)) => return Ok(Err(RepoPathRefusal::Path(message))),
    };
    if let Some(primary) = &primary
        && is_under_any_root(&candidate, std::slice::from_ref(primary))
    {
        return Ok(Ok(candidate));
    }
    if let Some(registered) = registered_overlay(client, machine, project, project_path).await? {
        return Ok(Ok(PathBuf::from(registered)));
    }
    let mut roots: Vec<String> = primary.into_iter().collect();
    let outside = if let Some(task_id) = task_id {
        roots.extend(task_allowed_roots(client, task_id, machine).await?);
        OUTSIDE_MESSAGE
    } else {
        if scope.any_registered_root {
            roots.extend(registered_project_roots(client, machine).await?);
        }
        PROJECT_OUTSIDE_MESSAGE
    };
    Ok(if is_under_any_root(&candidate, &roots) {
        Ok(candidate)
    } else {
        Err(RepoPathRefusal::Path(outside.to_owned()))
    })
}

/// `_registered_project_roots`: every project's checkout root on this machine.
async fn registered_project_roots(client: &Client, machine: &str) -> Result<Vec<String>, Error> {
    client
        .query(
            "SELECT root_path FROM project_checkouts WHERE machine_id = $1::text::uuid",
            &[&machine],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect()
}

/// A `require_root` refusal.
#[derive(Debug)]
pub enum RootError {
    /// `CheckoutSentinelRejectedError`.
    Sentinel(String),
    /// `CheckoutNotFoundError`; the message is rebuilt where it is reported.
    NotFound,
}

/// The primary checkout of a machine and project, bound as `$1` and `$2`.
const ROOT_SQL: &str = "SELECT root_path FROM project_checkouts
                        WHERE machine_id::text = $1 AND project_id::text = $2";

/// A worktree or clone of a machine and project registered under one of the `$3` spellings.
const OVERLAY_SQL: &str = "SELECT worktree_path AS path FROM worktrees
     WHERE machine_id::text = $1 AND project_id::text = $2 AND worktree_path = ANY($3)
     UNION ALL
     SELECT clone_path AS path FROM clones
     WHERE machine_id::text = $1 AND project_id::text = $2 AND clone_path = ANY($3)
     LIMIT 1";

/// `_reject_checkout_sentinel`.
fn sentinel(project: &str) -> Option<RootError> {
    CHECKOUT_FREE_PROJECT_IDS.contains(&project).then(|| {
        RootError::Sentinel(format!(
            "checkout-free sentinel project {project} cannot own a checkout"
        ))
    })
}

fn root_of(row: Option<Row>) -> Result<Result<String, RootError>, Error> {
    Ok(match row {
        Some(row) => Ok(row.try_get(0)?),
        None => Err(RootError::NotFound),
    })
}

/// `require_root`: the primary checkout of `project` on `machine`.
pub async fn require_root(
    client: &Client,
    project: &str,
    machine: &str,
) -> Result<Result<String, RootError>, Error> {
    if let Some(refusal) = sentinel(project) {
        return Ok(Err(refusal));
    }
    root_of(client.query_opt(ROOT_SQL, &[&machine, &project]).await?)
}

/// [`require_root`] read inside `tx`.
pub async fn require_root_in(
    tx: &Transaction<'_>,
    project: &str,
    machine: &str,
) -> Result<Result<String, RootError>, TransactionError> {
    if let Some(refusal) = sentinel(project) {
        return Ok(Err(refusal));
    }
    Ok(root_of(
        tx.query_opt(ROOT_SQL, &[&machine, &project]).await?,
    )?)
}

impl RootError {
    /// Python's message for this refusal.
    #[must_use]
    pub fn message(self, project: &str, machine: &str) -> String {
        match self {
            Self::Sentinel(message) => message,
            Self::NotFound => format!("no checkout for machine {machine} project {project}"),
        }
    }
}

/// Return the stored source root registered for this machine and project.
///
/// The caller supplies the canonical marker root observed on the node. It may
/// supply a raw spelling after proving that it names the same held root.
/// Both spellings are used as lookup keys without filesystem access on the hub.
pub async fn registered_workspace_source(
    client: &Client,
    machine: &str,
    project: &str,
    observed_root: &str,
    verified_raw_root: Option<&str>,
) -> Result<Option<String>, Error> {
    let candidates: Vec<_> = [Some(observed_root), verified_raw_root]
        .into_iter()
        .flatten()
        .collect();
    match require_root(client, project, machine).await? {
        Ok(root) if candidates.contains(&root.as_str()) => return Ok(Some(root)),
        Err(RootError::Sentinel(_)) => return Ok(None),
        _ => {}
    }
    let row = client
        .query_opt(OVERLAY_SQL, &[&machine, &project, &candidates])
        .await?;
    row.map(|row| row.try_get(0)).transpose()
}

/// `_registered_operation_overlay`: a worktree or clone of this machine and project
/// registered under the canonical or the raw spelling of `overlay_path`.
pub async fn registered_overlay(
    client: &Client,
    machine: &str,
    project: &str,
    overlay_path: &str,
) -> Result<Option<String>, Error> {
    let candidates = overlay_spellings(overlay_path);
    let row = client
        .query_opt(OVERLAY_SQL, &[&machine, &project, &candidates])
        .await?;
    row.map(|row| row.try_get(0)).transpose()
}

/// [`registered_overlay`] read inside `tx`.
pub async fn registered_overlay_in(
    tx: &Transaction<'_>,
    machine: &str,
    project: &str,
    overlay_path: &str,
) -> Result<Option<String>, TransactionError> {
    let candidates = overlay_spellings(overlay_path);
    let row = tx
        .query_opt(OVERLAY_SQL, &[&machine, &project, &candidates])
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}

/// A path conflict already refused by the edit or commit ownership guard.
#[derive(Debug)]
pub struct LivePathConflict {
    pub task_id: String,
    pub reference: String,
    pub paths: String,
}

impl std::fmt::Display for LivePathConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Paths {paths} are live-attributed to {reference}; select {reference} with claim_task or finish that task before editing them.",
            paths = self.paths,
            reference = self.reference,
        )
    }
}

impl LivePathConflict {
    /// Resolve guidance from the holder's registered checkout without affecting the refusal.
    pub async fn message_in(
        &self,
        tx: &Transaction<'_>,
        holder: &str,
        checkout: &str,
    ) -> Result<String, TransactionError> {
        let spellings = overlay_spellings(checkout);
        let row = tx
            .query_opt(
                "WITH owner_scope AS (
                     SELECT s.machine_id, t.project_id, t.id AS owner_id
                     FROM sessions s
                     JOIN tasks t ON t.project_id = s.project_id
                     WHERE s.id::text = $1 AND t.id::text = $2
                 ), bindings AS (
                     SELECT task_id FROM worktrees JOIN owner_scope USING (machine_id, project_id)
                     WHERE worktree_path = ANY($3) AND status <> 'deleting'
                     UNION ALL
                     SELECT task_id FROM clones JOIN owner_scope USING (machine_id, project_id)
                     WHERE clone_path = ANY($3) AND status <> 'cleanup'
                 )
                 SELECT (
                     SELECT worktree_path FROM worktrees
                     JOIN owner_scope USING (machine_id, project_id)
                     WHERE task_id = owner_id AND status = 'active'
                     ORDER BY created_at DESC, id LIMIT 1
                 )
                 FROM owner_scope
                 WHERE (SELECT count(*) FROM bindings) = 1
                   AND EXISTS (SELECT 1 FROM bindings WHERE task_id <> owner_id)",
                &[&holder, &self.task_id, &spellings],
            )
            .await?;
        let Some(row) = row else {
            return Ok(self.to_string());
        };
        let reference = &self.reference;
        let paths = &self.paths;
        Ok(match row.try_get::<_, Option<String>>(0)? {
            Some(path) => {
                format!(
                    "Paths {paths} are live-attributed to {reference}; edit them in {reference}'s worktree at {path}."
                )
            }
            None => {
                format!(
                    "Paths {paths} are live-attributed to {reference}, which has no registered worktree; finish {reference} before editing them."
                )
            }
        })
    }
}

/// The canonical spelling of `overlay_path`, then its raw spelling when that differs.
pub(crate) fn overlay_spellings(overlay_path: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Ok(canonical) = std::fs::canonicalize(lexical_normal(Path::new(overlay_path)))
        && let Some(text) = canonical.to_str()
    {
        candidates.push(text.to_owned());
    }
    if !candidates.iter().any(|text| text == overlay_path) {
        candidates.push(overlay_path.to_owned());
    }
    candidates
}

/// `_task_allowed_roots` after the primary checkout: artifact worktrees and clones of the
/// task and its ancestors, then this machine's active worktrees and clones.
async fn task_allowed_roots(
    client: &Client,
    task_id: &str,
    machine: &str,
) -> Result<Vec<String>, Error> {
    let mut roots = Vec::new();
    let mut seen = Vec::new();
    let mut current = Some(task_id.to_owned());
    while let Some(id) = current.take() {
        if seen.contains(&id) {
            break;
        }
        if let Some(row) = client
            .query_opt(
                "SELECT worktree_path, clone_path FROM task_artifacts
                 WHERE task_id = $1::text::uuid",
                &[&id],
            )
            .await?
        {
            for index in 0..2 {
                if let Some(path) = row.try_get::<_, Option<String>>(index)?
                    && !path.is_empty()
                {
                    roots.push(path);
                }
            }
        }
        current = client
            .query_opt(
                "SELECT parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?
            .map(|row| row.try_get::<_, Option<String>>(0))
            .transpose()?
            .flatten();
        seen.push(id);
    }
    // `list_worktrees(status="active", limit=1000)` and `list_clones(status="active",
    // limit=1000)` on the current machine (`storage/worktrees.py:387-437`,
    // `storage/clones.py:386-426`).
    for sql in [
        "SELECT worktree_path FROM worktrees WHERE machine_id::text = $1 AND status = 'active'
         ORDER BY created_at DESC LIMIT 1000",
        "SELECT clone_path FROM clones
         WHERE status != 'cleanup' AND machine_id::text = $1 AND status = 'active'
         ORDER BY created_at DESC LIMIT 1000",
    ] {
        for row in client.query(sql, &[&machine]).await? {
            roots.push(row.try_get(0)?);
        }
    }
    Ok(roots)
}

/// `os.path.normpath`: drop `.` and fold `..` lexically.
pub fn lexical_normal(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => parts.push(component),
            },
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return PathBuf::from(".");
    }
    parts.iter().collect()
}

/// `_resolve_path`: `Path(path).expanduser().absolute()` with the macOS `/var` alias.
/// `~user` is not expanded.
fn resolve_path(path: &str) -> PathBuf {
    let home = std::env::var_os("HOME");
    let expanded = match (path.strip_prefix('~'), home) {
        (Some(rest), Some(home))
            if rest.is_empty() || rest.starts_with(std::path::is_separator) =>
        {
            PathBuf::from(home).join(rest.trim_start_matches(std::path::is_separator))
        }
        _ => PathBuf::from(path),
    };
    let absolute = std::path::absolute(&expanded).unwrap_or(expanded);
    normalize_platform_alias(absolute)
}

/// `_normalize_platform_path_alias`: `/var/...` reads as `/private/var/...` on macOS.
#[cfg(target_os = "macos")]
fn normalize_platform_alias(path: PathBuf) -> PathBuf {
    let mut components = path.components();
    let (Some(Component::RootDir), Some(Component::Normal(first))) =
        (components.next(), components.next())
    else {
        return path;
    };
    let var = Path::new("/var");
    if first != "var" || !var.is_symlink() {
        return path;
    }
    match var.canonicalize() {
        Ok(real) if real == Path::new("/private/var") => real.join(components.as_path()),
        _ => path,
    }
}

#[cfg(not(target_os = "macos"))]
fn normalize_platform_alias(path: PathBuf) -> PathBuf {
    path
}

/// `_resolve_existing_dir`.
fn resolve_existing_dir(path: &str, label: &str) -> Result<PathBuf, String> {
    let candidate = resolve_path(path);
    stat_existing_dir(&candidate, label)?;
    Ok(candidate)
}

/// A directory identity: device and inode on Unix, the checked path elsewhere.
#[derive(PartialEq, Eq)]
struct Identity(#[cfg(unix)] (u64, u64), #[cfg(not(unix))] PathBuf);

/// `_stat_existing_dir` / `_open_dir_no_symlinks`: walk `path` one component at a time,
/// refusing a symlink or non-directory component, and open each directory.
fn stat_existing_dir(path: &Path, label: &str) -> Result<Identity, String> {
    walk_existing_dir(path, label, |_| {})
}

/// The walk behind [`stat_existing_dir`]. `before_open` runs between a component's check
/// and its open, where a test swaps the component for a symlink.
fn walk_existing_dir(
    path: &Path,
    label: &str,
    mut before_open: impl FnMut(&Path),
) -> Result<Identity, String> {
    if !path.is_absolute() {
        return Err(format!(
            "{label} must be an absolute path: {}",
            path.display()
        ));
    }
    // `_raise_path_error`.
    let fail = |error: &io::Error| match error.kind() {
        io::ErrorKind::NotFound => format!("{label} does not exist: {}", path.display()),
        io::ErrorKind::NotADirectory => {
            format!("{label} is not a directory: {}", path.display())
        }
        #[cfg(unix)]
        _ if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            format!("{label} contains symlink component: {}", path.display())
        }
        _ => format!(
            "{label} cannot be opened safely: {}: {error}",
            path.display()
        ),
    };
    let root = path.ancestors().last().unwrap_or(path);
    let mut current = root.to_path_buf();
    let mut dir = Walker::open_root(root).map_err(|error| fail(&error))?;
    for component in path.components().skip(root.components().count()) {
        let name = component.as_os_str();
        current.push(name);
        match dir.kind(name).map_err(|error| fail(&error))? {
            Kind::Directory => {}
            Kind::Symlink => {
                return Err(format!(
                    "{label} contains symlink component: {}",
                    current.display()
                ));
            }
            Kind::Other => {
                return Err(format!("{label} is not a directory: {}", path.display()));
            }
        }
        before_open(&current);
        dir.enter(name).map_err(|error| fail(&error))?;
    }
    dir.identity(path).map_err(|error| fail(&error))
}

/// What the walk saw at a component, without following it.
enum Kind {
    Directory,
    Symlink,
    Other,
}

/// The directory the walk holds: each component is checked and opened relative to its
/// parent's descriptor, so no component is resolved by path a second time.
#[cfg(unix)]
struct Walker(std::fs::File);

#[cfg(unix)]
impl Walker {
    /// `os.open(parts[0], O_RDONLY | O_DIRECTORY)`.
    fn open_root(root: &Path) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        Ok(Self(
            retry(|| rustix::fs::open(root, flags, Mode::empty()))?.into(),
        ))
    }

    /// `os.stat(part, dir_fd=fd, follow_symlinks=False)`.
    fn kind(&self, name: &OsStr) -> io::Result<Kind> {
        use rustix::fs::{AtFlags, FileType};
        let status = retry(|| rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW))?;
        Ok(match FileType::from_raw_mode(status.st_mode) {
            FileType::Directory => Kind::Directory,
            FileType::Symlink => Kind::Symlink,
            _ => Kind::Other,
        })
    }

    /// `os.open(part, O_RDONLY | O_DIRECTORY | O_NOFOLLOW, dir_fd=fd)`: a component swapped
    /// for a symlink after `kind` fails here (ELOOP on Linux, ENOTDIR on Darwin). An
    /// unreadable directory is refused.
    fn enter(&mut self, name: &OsStr) -> io::Result<()> {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        self.0 = retry(|| rustix::fs::openat(&self.0, name, flags, Mode::empty()))?.into();
        Ok(())
    }

    /// `os.fstat` of the final descriptor.
    fn identity(&self, _path: &Path) -> io::Result<Identity> {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = self.0.metadata()?;
        Ok(Identity((metadata.dev(), metadata.ino())))
    }
}

/// Repeats a call interrupted by a signal, as Python's `os` functions do (PEP 475).
#[cfg(unix)]
fn retry<T>(mut call: impl FnMut() -> rustix::io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(rustix::io::Errno::INTR) => {}
            result => return result.map_err(io::Error::from),
        }
    }
}

/// Without descriptor-relative calls, each component is checked by path.
#[cfg(not(unix))]
struct Walker(PathBuf);

#[cfg(not(unix))]
impl Walker {
    fn open_root(root: &Path) -> io::Result<Self> {
        Ok(Self(root.to_path_buf()))
    }

    fn kind(&self, name: &OsStr) -> io::Result<Kind> {
        let metadata = std::fs::symlink_metadata(self.0.join(name))?;
        Ok(if metadata.file_type().is_symlink() {
            Kind::Symlink
        } else if metadata.is_dir() {
            Kind::Directory
        } else {
            Kind::Other
        })
    }

    fn enter(&mut self, name: &OsStr) -> io::Result<()> {
        self.0.push(name);
        Ok(())
    }

    fn identity(&self, path: &Path) -> io::Result<Identity> {
        std::fs::metadata(&self.0)?;
        Ok(Identity(path.to_path_buf()))
    }
}

/// `_is_under_any_root`: `candidate` is, or descends from, an existing root directory.
fn is_under_any_root(candidate: &Path, roots: &[String]) -> bool {
    let Ok(candidate_identity) = stat_existing_dir(candidate, "project_path") else {
        return false;
    };
    roots.iter().any(|root| {
        resolve_existing_dir(root, "registered repository")
            .and_then(|resolved| stat_existing_dir(&resolved, "registered repository"))
            .is_ok_and(|root| is_same_or_descendant(candidate, &candidate_identity, &root))
    })
}

/// `_is_same_or_descendant`: compare each ancestor's identity with the root's.
///
/// The walk climbs `candidate` with its `..` folded. Every component was checked to be a
/// real directory and never a symlink, so the folded path names the same directory and
/// its parents are the real ancestors; a lexical parent of `root/../outside` is `root`.
fn is_same_or_descendant(candidate: &Path, candidate_identity: &Identity, root: &Identity) -> bool {
    if candidate_identity == root {
        return true;
    }
    let folded = lexical_normal(candidate);
    let mut current = folded.as_path();
    while let Some(parent) = current.parent() {
        current = parent;
        match stat_existing_dir(current, "project_path parent") {
            Ok(identity) if identity == *root => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};

    use super::walk_existing_dir;

    /// A scratch tree under the real (symlink-free) temp directory, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir()
                .canonicalize()
                .expect("canonical temp dir")
                .join(format!("gtasks-{name}-{}", std::process::id()));
            std::fs::create_dir(&base).expect("scratch dir");
            Self(base)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `_open_dir_no_symlinks` opens each component relative to its parent with
    /// `O_NOFOLLOW`, so a component swapped for a symlink after its check is refused by
    /// the open itself (security review F2, ruling ccc0c1e8). The walk must never reach
    /// the swapped-in directory.
    #[test]
    fn a_component_swapped_for_a_symlink_after_its_check_is_refused() {
        let scratch = Scratch::new("swap");
        let real = scratch.0.join("real");
        let decoy = scratch.0.join("decoy");
        std::fs::create_dir_all(real.join("inner")).expect("checked tree");
        std::fs::create_dir_all(decoy.join("inner")).expect("decoy tree");
        let target = real.join("inner");

        let result = walk_existing_dir(&target, "project_path", |current: &Path| {
            if current == real {
                std::fs::rename(&real, scratch.0.join("moved")).expect("move the checked dir");
                std::os::unix::fs::symlink(&decoy, &real).expect("swap in a symlink");
            }
        });

        // `_raise_path_error` (task_repo_paths.py:430) maps the errno of the
        // `O_DIRECTORY | O_NOFOLLOW` open of the swapped component, and platforms differ on
        // that errno for a final-component symlink. Repeat the same open here and expect
        // Python's message for the errno this platform returns.
        let opened = rustix::fs::open(
            &real,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        );
        let reason = match opened.err() {
            Some(rustix::io::Errno::LOOP) => "contains symlink component",
            Some(rustix::io::Errno::NOTDIR) => "is not a directory",
            other => panic!(
                "opening the swapped component must fail with ELOOP or ENOTDIR, got {other:?}"
            ),
        };
        assert_eq!(
            result.err(),
            Some(format!("project_path {reason}: {}", target.display()))
        );
    }
}
