//! Marker-first local project initialization for the REST surface.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::request::Parts;
use chrono::Utc;
use gobby_core::files_home::{ReadOnlyFilesHome, RelPath};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT, Metadata, MetadataGuard, MetadataRefusal};
use gobby_core::route_family::ProxiedCheck;
use rustix::fs::{Mode, OFlags, open};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::services::ProjectServices;
use crate::verification::{MAX_MARKER_BYTES, RefreshError, merge_held};

use super::checkouts::{CheckoutMutationError, context, local_machine, sentinel, write};
use super::cwd_marker_checkout::{
    BlockReason, RegistrationContext, RegistrationStore, is_normalized, marker_path, python_repr,
};
use super::read::{Times, payload};
use super::repository::{CheckoutMachine, ProjectRow, Selection, projects};

/// The project that a local init registered or found.
#[derive(Debug)]
pub struct InitializedProject {
    pub id: Uuid,
    pub name: String,
    /// The checkout's root, which is a parent of the given folder when the marker is there.
    pub root: PathBuf,
    /// The marker was there before this init.
    pub already_existed: bool,
    /// The verification commands in the marker.
    pub verification: Option<Value>,
}

/// A registered checkout, before the caller's own rendering.
struct Registered {
    id: Uuid,
    row: ProjectRow,
    root: PathBuf,
    published: bool,
    created: bool,
    /// The marker after its refresh. A refresh can fail after the registration committed.
    refreshed: Result<Metadata, CheckoutMutationError>,
}

pub(super) async fn initialize(
    services: &ProjectServices,
    pool: &Arc<Pool>,
    parts: &Parts,
    root: String,
) -> Result<Value, CheckoutMutationError> {
    let machine = local_machine(services, &root, None)?;
    let context = context(services, parts, machine);
    let Registered {
        id,
        row,
        created,
        refreshed,
        ..
    } = register(pool, &context, machine, root, None).await?;
    let response = filesystem(move || Ok(payload(&row, Times::Z, true))).await?;
    if created {
        services.checkout_event("checkout_registered", id, &response["checkout"]);
    }
    refreshed?;
    Ok(response)
}

/// Initializes a checkout for a command on this machine. A new marker takes `name`, or the
/// folder's name; an existing one keeps its own. `session` is the calling agent's session.
pub async fn initialize_local(
    pool: &Arc<Pool>,
    home: &Path,
    session: Option<Uuid>,
    root: String,
    name: Option<&str>,
) -> Result<InitializedProject, CheckoutMutationError> {
    let machine = read_machine_id_from_home(home)
        .ok()
        .and_then(|machine| Uuid::parse_str(&machine).ok())
        .ok_or_else(|| {
            CheckoutMutationError::Conflict(
                "MissingMachineContextError",
                "Local machine ID is unavailable".into(),
            )
        })?;
    let context = RegistrationContext {
        local_machine_id: Some(machine),
        local_session_id: session,
        gobby_home: home,
    };
    let registered = register(pool, &context, machine, root, name).await?;
    let mut marker = registered.refreshed?;
    Ok(InitializedProject {
        id: registered.id,
        name: registered.row.name,
        root: registered.root,
        already_existed: !registered.published,
        verification: marker.remove("verification"),
    })
}

async fn register(
    pool: &Arc<Pool>,
    context: &RegistrationContext<'_>,
    machine: Uuid,
    root: String,
    requested_name: Option<&str>,
) -> Result<Registered, CheckoutMutationError> {
    let (requested, directory) = filesystem(move || resolve_root(&root)).await?;
    if let Some(reason) = pool.block_reason(context, machine, &requested).await? {
        return Err(blocked(reason, &requested, machine));
    }
    let start = requested.clone();
    let (root, directory, has_marker) =
        filesystem(move || select_checkout(requested, directory)).await?;
    if root != start
        && let Some(reason) = pool.block_reason(context, machine, &root).await?
    {
        return Err(blocked(reason, &root, machine));
    }
    utf8_root(&root)?;
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let selected = root.clone();
    let new_name = requested_name
        .filter(|name| !name.is_empty())
        .map_or_else(|| name.clone(), str::to_owned);
    let (binding, marker, published) =
        filesystem(move || bind_marker(selected, directory, has_marker, &new_name)).await?;
    let binding = Arc::new(binding);
    let id = marker
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| malformed(&root))?;
    let marker_id = marker["id"].as_str().ok_or_else(|| malformed(&root))?;
    let marker_name = marker
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let result = register_marker(
        pool,
        machine,
        id,
        marker_id,
        &binding,
        marker_name.unwrap_or(&name),
    )
    .await;
    let created = match result {
        Ok(created) => created,
        Err(error) => {
            if published
                && matches!(&error, CheckoutMutationError::Conflict(kind, _) if matches!(*kind,
                    "NameAttachRejectedError" | "CheckoutRootTakenError" | "OverlayRegistrationRejectedError"))
            {
                let cleanup = Arc::clone(&binding);
                if filesystem(move || cleanup.remove_owned_marker(&marker))
                    .await
                    .is_err()
                {
                    tracing::warn!("Could not clean up project marker");
                }
            }
            return Err(error);
        }
    };
    let row = projects(
        pool,
        Selection::One(id),
        CheckoutMachine {
            id: Some(machine),
            required: true,
        },
    )
    .await?
    .pop()
    .ok_or_else(|| CheckoutMutationError::Internal(format!("Project {id} not found after init")))?;
    let rename = (marker_name != Some(row.name.as_str())).then(|| row.name.clone());
    let marker_id = marker_id.to_owned();
    let refreshed = filesystem(move || binding.refresh_marker(&marker_id, rename.as_deref())).await;
    Ok(Registered {
        id,
        row,
        root,
        published,
        created,
        refreshed,
    })
}

async fn register_marker(
    pool: &Arc<Pool>,
    machine: Uuid,
    project: Uuid,
    marker_id: &str,
    binding: &Arc<MarkerBinding>,
    marker_name: &str,
) -> Result<bool, CheckoutMutationError> {
    sentinel(project)?;
    let root = utf8_root(&binding.root)?;
    pool.transaction(None, async |tx| {
        let created = write_project_and_checkout(tx, machine, project, root, marker_name).await?;
        let binding = Arc::clone(binding);
        let marker_id = marker_id.to_owned();
        filesystem(move || binding.validate_marker(&marker_id).map(|_| ())).await?;
        Ok(created)
    })
    .await
}

async fn write_project_and_checkout(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
    root: &str,
    marker_name: &str,
) -> Result<bool, CheckoutMutationError> {
    let existing = tx
        .query_opt(
            "SELECT name, deleted_at IS NOT NULL FROM projects WHERE id = $1 FOR UPDATE",
            &[&project],
        )
        .await?;
    let (name, statement, check_name) = match existing {
        Some(row) => {
            let name: String = row.try_get(0).map_err(TransactionError::from)?;
            let archived: bool = row.try_get(1).map_err(TransactionError::from)?;
            if archived {
                (
                    name,
                    "UPDATE projects SET deleted_at = NULL, updated_at = now() WHERE id = $1 AND name = $2",
                    true,
                )
            } else {
                return write(tx, machine, project, root, false).await;
            }
        }
        None => (
            marker_name.to_owned(),
            "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            false,
        ),
    };
    let name_conflict = || {
        CheckoutMutationError::Conflict(
            "NameAttachRejectedError",
            if check_name {
                format!(
                    "project name {} is active on another project",
                    python_repr(&name)
                )
            } else {
                format!(
                    "project name {} already exists; init is marker-authoritative",
                    python_repr(&name)
                )
            },
        )
    };
    if tx
        .query_opt(
            "SELECT 1 FROM projects WHERE name = $1 AND id <> $2
             AND (NOT $3 OR deleted_at IS NULL) LIMIT 1",
            &[&name, &project, &check_name],
        )
        .await?
        .is_some()
    {
        return Err(name_conflict());
    }
    let changed = tx.execute(statement, &[&project, &name]).await.map_err(|error| {
            if matches!(&error, TransactionError::Server(cause) if cause.as_db_error().and_then(|error| error.constraint()) == Some("idx_projects_active_name")) {
                name_conflict()
            } else {
                error.into()
            }
        })?;
    if changed == 0
        && tx
            .query_opt(
                "SELECT 1 FROM projects WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
                &[&project],
            )
            .await?
            .is_none()
    {
        return Err(name_conflict());
    }
    write(tx, machine, project, root, false).await
}

fn resolve_root(requested: &str) -> Result<(PathBuf, File), CheckoutMutationError> {
    let path = Path::new(requested);
    let invalid = || {
        CheckoutMutationError::InvalidRoot(format!(
            "checkout root {} is not a platform-local normalized absolute path",
            python_repr(requested)
        ))
    };
    if !path.is_absolute() || !is_normalized(requested) {
        return Err(invalid());
    }
    let original = path.metadata().map_err(|_| invalid())?;
    let root = path.canonicalize().map_err(|_| invalid())?;
    let directory = open_checkout(&root).map_err(|_| invalid())?;
    let held = directory.metadata().map_err(|_| invalid())?;
    if (original.dev(), original.ino()) != (held.dev(), held.ino()) {
        return Err(invalid());
    }
    Ok((root, directory))
}

pub(super) fn open_checkout(root: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    open(root, flags, Mode::empty())
        .map(File::from)
        .map_err(io::Error::from)
}

fn require_current_checkout(root: &Path, held: &File) -> Result<(), CheckoutMutationError> {
    if !checkout_is_current(root, held).map_err(io_error)? {
        return Err(stale(root));
    }
    Ok(())
}

pub(super) fn checkout_is_current(root: &Path, held: &File) -> io::Result<bool> {
    let Ok(current) = open_checkout(root) else {
        return Ok(false);
    };
    let current = current.metadata()?;
    let held = held.metadata()?;
    Ok((current.dev(), current.ino()) == (held.dev(), held.ino()))
}

fn select_checkout(
    requested: PathBuf,
    directory: File,
) -> Result<(PathBuf, File, bool), CheckoutMutationError> {
    require_current_checkout(&requested, &directory)?;
    for candidate in requested.ancestors() {
        match fs::symlink_metadata(marker_path(candidate)) {
            Ok(_) => {
                if candidate == requested {
                    return Ok((requested, directory, true));
                }
                let parent = open_checkout(candidate).map_err(io_error)?;
                require_current_checkout(&requested, &directory)?;
                return Ok((candidate.to_path_buf(), parent, true));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok((requested, directory, false))
}

pub(super) async fn check_proxied_marker(
    requested: String,
    root: String,
    project: Uuid,
) -> ProxiedCheck {
    use ProxiedCheck::{Mismatch, Skipped, Verified};

    tokio::task::spawn_blocking(move || {
        let same_root = requested == root;
        let root = Path::new(&root);
        // A successful init can select a marker above the requested directory.
        let directory = if same_root {
            open_checkout(root).ok()?
        } else {
            let (requested, directory) = resolve_root(&requested).ok()?;
            let (selected, directory, _) = select_checkout(requested, directory).ok()?;
            if selected != root {
                return Some(Mismatch("/checkout/root_path".into()));
            }
            directory
        };
        let home = ReadOnlyFilesHome::hold_readable(root).ok()?;
        let path = RelPath::new(".gobby/project.json").ok()?;
        let file = home.open_read(&path).ok()?;
        let len = file.len();
        if len > super::MUTATION_BODY_LIMIT as u64 {
            return None;
        }
        let mut bytes = Vec::new();
        home.read_range(&file, 0..len, &mut bytes).ok()?;
        let current = home.open_read(&path).ok()?;
        if current.identity() != file.identity()
            || current.len() != len
            || !checkout_is_current(root, &directory).ok()?
        {
            return None;
        }
        let id = serde_json::from_slice::<Metadata>(&bytes)
            .ok()
            .and_then(|marker| marker.get("id")?.as_str()?.parse::<Uuid>().ok());
        Some(if id == Some(project) {
            Verified
        } else {
            Mismatch("project marker ID".into())
        })
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(Skipped)
}

struct MarkerBinding {
    root: PathBuf,
    directory: File,
    guard: MetadataGuard,
}

fn bind_marker(
    root: PathBuf,
    directory: File,
    has_marker: bool,
    name: &str,
) -> Result<(MarkerBinding, Metadata, bool), CheckoutMutationError> {
    require_current_checkout(&root, &directory)?;
    let guard = if has_marker {
        project_metadata::lock_in(&directory, &root, MAX_LOCK_WAIT)
    } else {
        project_metadata::lock_or_create_in(&directory, &root, MAX_LOCK_WAIT)
    }
    .map_err(|error| metadata_error(&root, error))?;
    let binding = MarkerBinding {
        root,
        directory,
        guard,
    };
    binding.require_current()?;
    if let Some(marker) = binding.read()? {
        return Ok((binding, marker, false));
    }
    if has_marker {
        return Err(malformed(&binding.root));
    }
    let marker = Metadata::from_iter([
        ("id".into(), json!(Uuid::new_v4().to_string())),
        ("name".into(), json!(name)),
        ("created_at".into(), json!(Utc::now().to_rfc3339())),
    ]);
    if binding.guard.publish(&marker).map_err(io_error)? {
        return Ok((binding, marker, true));
    }
    let marker = binding.read()?.ok_or_else(|| malformed(&binding.root))?;
    Ok((binding, marker, false))
}

impl MarkerBinding {
    fn require_current(&self) -> Result<(), CheckoutMutationError> {
        require_current_checkout(&self.root, &self.directory)?;
        if !self
            .guard
            .is_current_in(&self.directory)
            .map_err(|error| metadata_error(&self.root, error))?
        {
            return Err(stale(&self.root));
        }
        Ok(())
    }

    fn read(&self) -> Result<Option<Metadata>, CheckoutMutationError> {
        self.guard
            .read()
            .map_err(|error| metadata_error(&self.root, error))
    }

    fn validate_marker(&self, expected_id: &str) -> Result<Metadata, CheckoutMutationError> {
        self.require_current()?;
        self.read()?
            .filter(|marker| marker.get("id").and_then(Value::as_str) == Some(expected_id))
            .ok_or_else(|| stale(&self.root))
    }

    fn remove_owned_marker(&self, published: &Metadata) -> Result<(), CheckoutMutationError> {
        self.require_current()?;
        if self.read()?.as_ref() == Some(published) {
            self.guard.remove().map_err(io_error)?;
        }
        Ok(())
    }

    /// Applies the registered name, when it differs, and the verification commands
    /// under the guard and checkout descriptor held since the marker was bound.
    fn refresh_marker(
        &self,
        id: &str,
        name: Option<&str>,
    ) -> Result<Metadata, CheckoutMutationError> {
        let mut marker = self.validate_marker(id)?;
        let renamed = name.is_some();
        if let Some(name) = name {
            marker.insert("name".into(), json!(name));
        }
        let verified = merge_held(&self.directory, &mut marker)
            .map_err(|error| refresh_error(&self.root, error))?;
        if !(renamed || verified) {
            return Ok(marker);
        }
        self.require_current()?;
        self.guard
            .replace_preserving_mode(&marker, MAX_MARKER_BYTES)
            .map_err(io_error)?;
        Ok(marker)
    }
}

fn utf8_root(root: &Path) -> Result<&str, CheckoutMutationError> {
    root.to_str()
        .ok_or_else(|| CheckoutMutationError::InvalidRoot("checkout root is not UTF-8".into()))
}

fn blocked(reason: BlockReason, path: &Path, machine: Uuid) -> CheckoutMutationError {
    match reason {
        BlockReason::RegisteredOverlay => CheckoutMutationError::Conflict("OverlayRegistrationRejectedError", format!("root {} is a registered overlay on machine {machine}", path.display())),
        BlockReason::IsolatedSession | BlockReason::IsolationPath => CheckoutMutationError::Conflict("IsolatedAgentProjectPathError", "project repo_path cannot be changed from an isolated agent session or to an isolation path (registered or under the worktrees/clones roots)".into()),
    }
}

fn malformed(root: &Path) -> CheckoutMutationError {
    CheckoutMutationError::Conflict(
        "MarkerMismatchError",
        format!("malformed marker at {}", marker_path(root).display()),
    )
}

fn stale(root: &Path) -> CheckoutMutationError {
    CheckoutMutationError::Conflict(
        "MarkerMismatchError",
        format!(
            "checkout or project marker at {} changed during init",
            root.display()
        ),
    )
}

fn metadata_error(root: &Path, error: MetadataRefusal) -> CheckoutMutationError {
    match error {
        MetadataRefusal::Malformed | MetadataRefusal::NotObject => malformed(root),
        error => CheckoutMutationError::Internal(format!(
            "project metadata at {} unavailable: {error:?}",
            root.display()
        )),
    }
}

fn io_error(error: io::Error) -> CheckoutMutationError {
    CheckoutMutationError::Internal(error.to_string())
}

fn refresh_error(root: &Path, error: RefreshError) -> CheckoutMutationError {
    match error {
        RefreshError::ProjectChanged | RefreshError::MarkerMissing => stale(root),
        RefreshError::Metadata(refusal) => metadata_error(root, refusal),
        RefreshError::Io(error) => io_error(error),
        RefreshError::NoAcceptedSynthesis => {
            CheckoutMutationError::Internal("verification synthesis was not accepted".to_owned())
        }
    }
}

async fn filesystem<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, CheckoutMutationError> + Send + 'static,
) -> Result<T, CheckoutMutationError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|error| CheckoutMutationError::Internal(error.to_string()))?
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn fresh_init_refuses_a_replaced_checkout_before_publication() {
        let temp = tempfile::tempdir().expect("temporary checkout parent");
        let root = temp.path().join("checkout");
        let original = temp.path().join("original");
        fs::create_dir(&root).expect("checkout directory");
        let (root, directory) = resolve_root(root.to_str().expect("UTF-8 fixture path"))
            .expect("hold validated checkout directory");
        fs::rename(&root, &original).expect("move original checkout");
        fs::create_dir(&root).expect("replacement at the original path");

        assert!(matches!(
            bind_marker(root.clone(), directory, false, "checkout"),
            Err(CheckoutMutationError::Conflict("MarkerMismatchError", _))
        ));
        for candidate in [&root, &original] {
            let error = fs::symlink_metadata(candidate.join(".gobby"))
                .expect_err("stale checkout must be refused before directory creation");
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
        }
    }

    #[test]
    fn init_refuses_a_replaced_metadata_directory_even_with_an_identical_marker() {
        let temp = tempfile::tempdir().expect("temporary checkout");
        let (root, directory) = resolve_root(temp.path().to_str().expect("UTF-8 fixture path"))
            .expect("hold validated checkout directory");
        let (binding, marker, published) =
            bind_marker(root.clone(), directory, false, "checkout").expect("publish fresh marker");
        assert!(published);
        let id = marker["id"].as_str().expect("marker ID");
        binding.validate_marker(id).expect("current marker binding");
        let path = marker_path(&root);
        let bytes = fs::read(&path).expect("published bytes");
        let moved = root.join("original-metadata");
        fs::rename(root.join(".gobby"), &moved).expect("move held metadata directory");
        fs::create_dir(root.join(".gobby")).expect("create replacement metadata directory");
        fs::write(&path, &bytes).expect("keep marker contents identical in replacement");

        for result in [
            binding.validate_marker(id).map(|_| ()),
            binding.remove_owned_marker(&marker),
            binding.refresh_marker(id, Some("new-name")).map(|_| ()),
            binding.refresh_marker(id, None).map(|_| ()),
        ] {
            assert!(matches!(
                result,
                Err(CheckoutMutationError::Conflict("MarkerMismatchError", _))
            ));
        }
        assert_eq!(fs::read(path).expect("replacement marker"), bytes);
        assert_eq!(
            fs::read(moved.join("project.json")).expect("original marker"),
            bytes
        );
    }
}
