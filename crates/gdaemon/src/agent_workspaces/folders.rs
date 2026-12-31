//! Folder binding shared by the hub and node.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use gobby_core::files_home::{FilesHomeError, held_folder::HeldFolder};
use regex::Regex;
use serde_json::{Map, Number, Value, json};
use uuid::Uuid;

use super::unavailable;
use gobby_agents::workspaces::definition_binding::WorkspaceUnavailable;

pub(crate) struct FolderBinding<'a> {
    pub project_id: Uuid,
    pub project_name: &'a str,
    pub definition: &'a str,
    pub session_id: &'a str,
    pub seq: Number,
    pub persistent: bool,
    pub fence: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderRefusal {
    Unavailable,
    Changed,
    Conflict,
    Stale,
}

impl FolderRefusal {
    fn after_possible_change(self, changed: bool) -> Self {
        if changed { Self::Changed } else { self }
    }
}

use FolderRefusal::{Conflict, Stale, Unavailable};
type FolderResult<T> = Result<T, FolderRefusal>;

enum Folders<'a> {
    Hub,
    Node {
        home: &'a Path,
        handle: HeldFolder,
        changed: &'a Cell<bool>,
    },
}

impl Folders<'_> {
    fn node_dir(&self, path: &Path, create: bool) -> FolderResult<Option<HeldFolder>> {
        let Self::Node {
            home,
            handle,
            changed,
        } = self
        else {
            return Err(Unavailable);
        };
        let relative = path.strip_prefix(home).map_err(|_| Unavailable)?;
        let mut opened = None;
        for part in relative.components() {
            let parent = opened.as_ref().unwrap_or(handle);
            let name = part.as_os_str();
            opened = Some(match optional(parent.folder(name))? {
                Some(directory) => directory,
                None if create => {
                    changed.set(true);
                    let directory = parent.create_folder(name).map_err(|_| Unavailable)?;
                    parent.sync().map_err(|_| Unavailable)?;
                    directory
                }
                None => return Ok(None),
            });
        }
        Ok(opened)
    }

    fn node_parent(&self, path: &Path, create: bool) -> FolderResult<Option<HeldFolder>> {
        self.node_dir(path.parent().ok_or(Unavailable)?, create)
    }

    fn directory_exists(&self, path: &Path) -> FolderResult<bool> {
        match self {
            Self::Hub => directory_exists(path).map_err(|_| Unavailable),
            Self::Node { .. } => Ok(self.node_dir(path, false)?.is_some()),
        }
    }

    fn read(&self, path: &Path) -> FolderResult<Option<Vec<u8>>> {
        match self {
            Self::Hub => match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_file() => {
                    fs::read(path).map(Some).map_err(|_| Unavailable)
                }
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                _ => Err(Unavailable),
            },
            Self::Node { .. } => {
                let Some(parent) = self.node_parent(path, false)? else {
                    return Ok(None);
                };
                let Some(mut file) = optional(parent.open(leaf(path)?))? else {
                    return Ok(None);
                };
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).map_err(|_| Unavailable)?;
                Ok(Some(bytes))
            }
        }
    }

    fn create_dir_all(&self, path: &Path) -> FolderResult<()> {
        match self {
            Self::Hub => fs::create_dir_all(path).map_err(|_| Unavailable),
            Self::Node { .. } => self.node_dir(path, true)?.map(|_| ()).ok_or(Unavailable),
        }
    }

    fn names(&self, path: &Path) -> FolderResult<Vec<std::ffi::OsString>> {
        match self {
            Self::Hub => fs::read_dir(path)
                .map_err(|_| Unavailable)?
                .map(|entry| entry.map(|item| item.file_name()).map_err(|_| Unavailable))
                .collect(),
            Self::Node { .. } => self
                .node_dir(path, false)?
                .ok_or(Unavailable)?
                .names()
                .map_err(|_| Unavailable),
        }
    }

    fn has_entries(&self, path: &Path) -> FolderResult<bool> {
        match self {
            Self::Hub => fs::read_dir(path)
                .map_err(|_| Unavailable)?
                .next()
                .transpose()
                .map(|entry| entry.is_some())
                .map_err(|_| Unavailable),
            Self::Node { .. } => Ok(!self.names(path)?.is_empty()),
        }
    }

    fn entry_exists(&self, path: &Path) -> FolderResult<bool> {
        match self {
            Self::Hub => match fs::symlink_metadata(path) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
                Err(_) => Err(Unavailable),
            },
            Self::Node { .. } => {
                let Some(parent) = self.node_parent(path, false)? else {
                    return Ok(false);
                };
                let name = leaf(path)?;
                // A directory or other occupied entry is reserved even if we cannot open it.
                Ok(parent
                    .names()
                    .map_err(|_| Unavailable)?
                    .iter()
                    .any(|entry| entry == name))
            }
        }
    }

    fn legacy_directory(&self, path: &Path) -> FolderResult<bool> {
        match self {
            Self::Hub => {
                let kind = fs::symlink_metadata(path)
                    .map_err(|_| Unavailable)?
                    .file_type();
                if kind.is_symlink() && path.is_dir() {
                    return Err(Unavailable);
                }
                Ok(kind.is_dir())
            }
            Self::Node { .. } => {
                let parent = self.node_parent(path, false)?.ok_or(Unavailable)?;
                let name = leaf(path)?;
                match parent.folder(name) {
                    Ok(_) => Ok(true),
                    Err(_) => optional(parent.open(name)).map(|_| false),
                }
            }
        }
    }

    fn rename_directory(&self, from: &Path, to: &Path) -> FolderResult<()> {
        match self {
            Self::Hub => fs::rename(from, to).map_err(|_| Unavailable),
            Self::Node { changed, .. } => {
                let source = self.node_parent(from, false)?.ok_or(Unavailable)?;
                let destination = self.node_parent(to, false)?.ok_or(Unavailable)?;
                changed.set(true);
                source
                    .rename_folder_new_into(leaf(from)?, &destination, leaf(to)?)
                    .map_err(|_| Unavailable)
            }
        }
    }

    fn sync_directory(&self, path: &Path) -> FolderResult<()> {
        match self {
            Self::Hub => fs::File::open(path)
                .and_then(|file| file.sync_all())
                .map_err(|_| Unavailable),
            Self::Node { .. } => self
                .node_dir(path, false)?
                .ok_or(Unavailable)?
                .sync()
                .map_err(|_| Unavailable),
        }
    }

    fn save(&self, path: &Path, value: &Value) -> FolderResult<()> {
        let directory = path.parent().ok_or(Unavailable)?;
        match self {
            Self::Hub => {
                self.create_dir_all(directory)?;
                let mut temp =
                    tempfile::NamedTempFile::new_in(directory).map_err(|_| Unavailable)?;
                serde_json::to_writer(&mut temp, value).map_err(|_| Unavailable)?;
                temp.as_file().sync_all().map_err(|_| Unavailable)?;
                temp.persist(path).map_err(|_| Unavailable)?;
                self.sync_directory(directory)
            }
            Self::Node { changed, .. } => {
                let bytes = serde_json::to_vec(value).map_err(|_| Unavailable)?;
                let held = self.node_dir(directory, true)?.ok_or(Unavailable)?;
                changed.set(true);
                held.replace_file(leaf(path)?, &bytes)
                    .map_err(|_| Unavailable)
            }
        }
    }
}

fn optional<T>(result: Result<T, FilesHomeError>) -> FolderResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Unavailable),
    }
}

fn leaf(path: &Path) -> FolderResult<&OsStr> {
    path.file_name().ok_or(Unavailable)
}

pub(super) fn directory_exists(path: &Path) -> Result<bool, WorkspaceUnavailable> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(unavailable()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(unavailable()),
    }
}

pub(super) fn prepare_hub_project(
    root: &Path,
    project_id: Uuid,
    name: &str,
) -> Result<(PathBuf, PathBuf), WorkspaceUnavailable> {
    prepare_project(&Folders::Hub, root, project_id, name).map_err(|_| unavailable())
}

/// [`prepare_hub_project`]'s project folder, with a refusal kept apart from a failed file
/// operation: `None` where Python's `workspace_project_name` raises `ValueError`.
pub(super) fn hub_project_anchor(
    root: &Path,
    project_id: Uuid,
    name: &str,
) -> Result<Option<PathBuf>, WorkspaceUnavailable> {
    match prepare_project(&Folders::Hub, root, project_id, name) {
        Ok((project, _)) => Ok(Some(project)),
        Err(Conflict) => Ok(None),
        Err(_) => {
            let git = root.join(format!("{name}.git"));
            let marker = git.join("workspace-project.json");
            let refused = [root, &root.join(name), &git]
                .into_iter()
                .any(|path| fs::symlink_metadata(path).is_ok_and(|found| !found.is_dir()))
                || marker.is_symlink()
                || fs::read(&marker)
                    .is_ok_and(|bytes| serde_json::from_slice::<Value>(&bytes).is_err());
            if refused {
                Ok(None)
            } else {
                Err(unavailable())
            }
        }
    }
}

fn prepare_project(
    fs: &Folders<'_>,
    root: &Path,
    project_id: Uuid,
    name: &str,
) -> FolderResult<(PathBuf, PathBuf)> {
    let project = root.join(name);
    let git = root.join(format!("{name}.git"));
    if let Some(value) = check_project(fs, root, &project, &git, project_id, name)? {
        fs.save(&git.join("workspace-project.json"), &value)?;
    }
    Ok((project, git))
}

fn check_project(
    fs: &Folders<'_>,
    root: &Path,
    project: &Path,
    git: &Path,
    project_id: Uuid,
    name: &str,
) -> FolderResult<Option<Value>> {
    fs.directory_exists(root)?;
    let project_exists = fs.directory_exists(project)?;
    fs.directory_exists(git)?;
    let marker = git.join("workspace-project.json");
    let expected = json!({"project_id": project_id.to_string(), "name": name});
    let recorded = fs.read(&marker)?.map_or(Ok(Value::Null), |bytes| {
        serde_json::from_slice::<Value>(&bytes).map_err(|_| Unavailable)
    })?;
    if recorded.is_null() && !project_exists {
        Ok(Some(expected))
    } else if recorded == expected {
        Ok(None)
    } else {
        Err(Conflict)
    }
}

pub(super) fn bind_folder(
    root: &Path,
    project: &Path,
    git: &Path,
    request: &FolderBinding<'_>,
) -> Result<PathBuf, WorkspaceUnavailable> {
    bind_prepared(&Folders::Hub, root, project, git, request).map_err(|_| unavailable())
}

fn bind_prepared(
    fs: &Folders<'_>,
    root: &Path,
    project: &Path,
    git: &Path,
    request: &FolderBinding<'_>,
) -> FolderResult<PathBuf> {
    let folder = project.join(request.definition);
    if request.persistent {
        fs.directory_exists(root)?;
        fs.directory_exists(project)?;
        fs.directory_exists(git)?;
        let current = folder.join("current");
        let metadata = owner_file(git, request.definition);
        bind_persistent(fs, &current, &folder, &metadata, request)?;
        return Ok(current);
    }
    let child = folder.join(format!("session-{}", request.seq));
    for path in child.ancestors() {
        fs.directory_exists(path)?;
        if path == root {
            break;
        }
    }
    fs.create_dir_all(&child)?;
    Ok(child)
}

fn owner_file(git: &Path, definition: &str) -> PathBuf {
    git.join("workspace-owners")
        .join(format!("{definition}.json"))
}

pub(crate) fn bind_node_folder(home: &Path, request: FolderBinding<'_>) -> FolderResult<PathBuf> {
    // One node process owns this root. Serialize its marker, fence and rotation updates,
    // including binds that share a project marker but use different definitions.
    static BINDINGS: Mutex<()> = Mutex::new(());
    // A previous panic can leave an on-disk journal, which the next bind revalidates.
    let _binding = BINDINGS.lock().unwrap_or_else(PoisonError::into_inner);
    let home = home.canonicalize().map_err(|_| Unavailable)?;
    if home.to_str().is_none() {
        return Err(Unavailable);
    }
    let handle = HeldFolder::hold(&home).map_err(|_| Unavailable)?;
    let root = home.join("agents_workspaces");
    let project = root.join(request.project_name);
    let git_name = format!("{}.git", request.project_name);
    let git = root.join(&git_name);
    let definition = project.join(request.definition);
    let metadata = owner_file(&git, request.definition);
    for name in [
        request.project_name,
        git_name.as_str(),
        request.definition,
        leaf(&metadata)?.to_str().ok_or(Unavailable)?,
    ] {
        // The ancestor exists even when the project does not. Probe without creating anything.
        if let Err(error) = handle.folder(OsStr::new(name))
            && refused_component(error)
        {
            return Err(Unavailable);
        }
    }
    let changed = Cell::new(false);
    let fs = Folders::Node {
        home: &home,
        handle,
        changed: &changed,
    };
    let result = (|| {
        let marker = check_project(
            &fs,
            &root,
            &project,
            &git,
            request.project_id,
            request.project_name,
        )?;
        if request.persistent {
            let current = definition.join("current");
            inspect_persistent(&fs, &current, &definition, &metadata, &request)?;
        } else {
            let child = definition.join(format!("session-{}", request.seq));
            fs.directory_exists(&child)?;
        }
        if let Some(value) = marker {
            fs.save(&git.join("workspace-project.json"), &value)?;
        }
        let path = bind_prepared(&fs, &root, &project, &git, &request)?;
        let canonical = path.canonicalize().map_err(|_| Unavailable)?;
        let root = root.canonicalize().map_err(|_| Unavailable)?;
        if !canonical.starts_with(&root) || canonical == root || !fs.directory_exists(&path)? {
            return Err(Unavailable);
        }
        #[cfg(windows)]
        let canonical = windows_wire_path(&canonical, &root)?;
        Ok(canonical)
    })();
    result.map_err(|error| error.after_possible_change(changed.get()))
}

#[cfg(windows)]
fn strip_windows_wire_prefix(canonical: &Path) -> FolderResult<PathBuf> {
    use std::ffi::OsString;
    use std::path::{Component, Prefix};

    let mut components = canonical.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(Unavailable);
    };
    let mut plain = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut plain = OsString::from(r"\\");
            plain.push(server);
            plain.push(r"\");
            plain.push(share);
            plain
        }
        _ => return Err(Unavailable),
    };
    if components.next() != Some(Component::RootDir) {
        return Err(Unavailable);
    }
    plain.push(r"\");
    plain.push(components.as_path().as_os_str());
    Ok(PathBuf::from(plain))
}

#[cfg(windows)]
fn windows_wire_path(canonical: &Path, root: &Path) -> FolderResult<PathBuf> {
    let plain = strip_windows_wire_prefix(canonical)?;
    let checked = plain.canonicalize().map_err(|_| Unavailable)?;
    if checked != canonical || checked == root || !checked.starts_with(root) {
        return Err(Unavailable);
    }
    Ok(plain)
}

fn refused_component(error: FilesHomeError) -> bool {
    match error {
        FilesHomeError::InvalidPath => true,
        FilesHomeError::Io(error) => {
            #[cfg(unix)]
            let too_long = libc::ENAMETOOLONG;
            #[cfg(windows)]
            let too_long = windows_sys::Win32::Foundation::ERROR_FILENAME_EXCED_RANGE as i32;
            #[cfg(not(any(unix, windows)))]
            let too_long = -1;
            error.raw_os_error() == Some(too_long)
        }
        _ => false,
    }
}

fn inspect_persistent(
    fs: &Folders<'_>,
    current: &Path,
    folder: &Path,
    metadata: &Path,
    request: &FolderBinding<'_>,
) -> FolderResult<Map<String, Value>> {
    let owners = metadata.parent().ok_or(Unavailable)?;
    fs.directory_exists(owners)?;
    let state = match fs.read(metadata)? {
        Some(bytes) => serde_json::from_slice(&bytes).map_err(|_| Unavailable)?,
        None => Map::new(),
    };
    let history = folder.join("history");
    fs.directory_exists(folder)?;
    fs.directory_exists(&history)?;
    let has_current = fs.directory_exists(current)?;
    if let Some(incoming) = request.fence {
        let (owner, fence) = match truthy(state.get("pending")) {
            Some(pending) => (
                Some(owner_id(pending.get("owner").ok_or(Unavailable)?)?),
                pending.get("fence"),
            ),
            None => (
                truthy(state.get("owner")).map(owner_id).transpose()?,
                state.get("fence"),
            ),
        };
        if let Some(owner) = owner {
            let fence = fence.map_or(Ok(0), |value| value.as_u64().ok_or(Unavailable))?;
            if incoming < fence || (incoming == fence && owner != request.session_id) {
                return Err(Stale);
            }
        } else if has_current && fs.has_entries(current)? {
            return Err(Conflict);
        }
    }
    Ok(state)
}

fn bind_persistent(
    fs: &Folders<'_>,
    current: &Path,
    folder: &Path,
    metadata: &Path,
    request: &FolderBinding<'_>,
) -> FolderResult<()> {
    let mut state = inspect_persistent(fs, current, folder, metadata, request)?;
    let mut owner = truthy(state.get("owner")).map(owner_id).transpose()?;
    let mut seq = state.get("seq").map(sequence).transpose()?;
    let history = folder.join("history");
    if let Some(pending) = truthy(state.get("pending")) {
        let archive = pending
            .get("archive")
            .and_then(Value::as_str)
            .filter(|name| archive_name(name))
            .ok_or(Unavailable)?;
        let next_owner = owner_id(pending.get("owner").ok_or(Unavailable)?)?;
        let next_seq = sequence(pending.get("seq").ok_or(Unavailable)?)?;
        let next_fence = request
            .fence
            .and_then(|_| pending.get("fence").and_then(Value::as_u64));
        finish_rotation(fs, folder, current, &history, archive)?;
        state = owner_state(next_owner, json!(next_seq), next_fence);
        fs.save(metadata, &json!(state))?;
        owner = state.get("owner").and_then(Value::as_str);
        seq = state.get("seq").and_then(Value::as_number);
    }
    fs.create_dir_all(folder)?;
    migrate_legacy(fs, folder, &history)?;
    if owner == Some(request.session_id) {
        fs.create_dir_all(current)?;
        if request.fence.is_some() && request.fence != state.get("fence").and_then(Value::as_u64) {
            let mut next = state;
            next.insert("fence".into(), json!(request.fence));
            fs.save(metadata, &json!(next))?;
        }
        return Ok(());
    }
    if fs.directory_exists(current)? {
        if owner.is_some() {
            let name = format!("session-{}", seq.ok_or(Unavailable)?);
            if !archive_name(&name) {
                return Err(Unavailable);
            }
            preserve_previous_archive(fs, &history, &name)?;
            let mut next =
                json!({"archive": name, "owner": request.session_id, "seq": request.seq});
            if let Some(fence) = request.fence {
                next["fence"] = json!(fence);
            }
            state.insert("pending".into(), next);
            fs.save(metadata, &Value::Object(state))?;
            finish_rotation(fs, folder, current, &history, &name)?;
        } else if fs.has_entries(current)? {
            return Err(Conflict);
        }
    }
    fs.create_dir_all(current)?;
    fs.save(
        metadata,
        &json!(owner_state(
            request.session_id,
            json!(request.seq),
            request.fence
        )),
    )
}

fn owner_state(owner: &str, seq: Value, fence: Option<u64>) -> Map<String, Value> {
    let mut state = Map::from_iter([("owner".into(), json!(owner)), ("seq".into(), seq)]);
    if let Some(fence) = fence {
        state.insert("fence".into(), json!(fence));
    }
    state
}

fn owner_id(value: &Value) -> FolderResult<&str> {
    value
        .as_str()
        .filter(|owner| !owner.is_empty())
        .ok_or(Unavailable)
}

fn sequence(value: &Value) -> FolderResult<&Number> {
    value
        .as_number()
        .filter(|seq| seq.is_i64() || seq.is_u64())
        .ok_or(Unavailable)
}

fn truthy(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    })
}

fn archive_name(name: &str) -> bool {
    static PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\Asession-\d+\z").expect("valid archive pattern"));
    PATTERN.is_match(name)
}

fn preserve_previous_archive(fs: &Folders<'_>, history: &Path, name: &str) -> FolderResult<()> {
    let archive = history.join(name);
    if fs.directory_exists(&archive)? {
        for suffix in 1..=u64::MAX {
            let candidate = history.join(format!("{name}.{suffix}"));
            if !fs.entry_exists(&candidate)? {
                fs.rename_directory(&archive, &candidate)?;
                return fs.sync_directory(history);
            }
        }
        return Err(Unavailable);
    }
    Ok(())
}

fn finish_rotation(
    fs: &Folders<'_>,
    folder: &Path,
    current: &Path,
    history: &Path,
    name: &str,
) -> FolderResult<()> {
    let archive = history.join(name);
    let current_exists = fs.directory_exists(current)?;
    if fs.directory_exists(&archive)? {
        if current_exists && fs.has_entries(current)? {
            return Err(Unavailable);
        }
    } else if current_exists {
        fs.create_dir_all(history)?;
        fs.rename_directory(current, &archive)?;
    } else {
        return Err(Unavailable);
    }
    fs.sync_directory(history)?;
    fs.create_dir_all(current)?;
    fs.sync_directory(folder)
}

fn migrate_legacy(fs: &Folders<'_>, folder: &Path, history: &Path) -> FolderResult<()> {
    let mut entries = fs.names(folder)?;
    entries.sort_unstable();
    for name in entries {
        let Some(name) = name.to_str().filter(|name| archive_name(name)) else {
            continue;
        };
        let legacy = folder.join(name);
        if fs.legacy_directory(&legacy)? {
            let archive = history.join(name);
            if fs.entry_exists(&archive)? {
                return Err(Unavailable);
            }
            fs.create_dir_all(history)?;
            fs.rename_directory(&legacy, &archive)?;
            fs.sync_directory(history)?;
            fs.sync_directory(folder)?;
        }
    }
    Ok(())
}

pub(super) fn checked_absolute_path(path: &Path) -> Result<(), WorkspaceUnavailable> {
    let text = path.to_str().ok_or_else(unavailable)?;
    if !path.is_absolute()
        || text.contains(['*', '?', '[', '{'])
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn canonical_path(path: &Path) -> Result<PathBuf, WorkspaceUnavailable> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let canonical = ancestor.canonicalize().map_err(|_| unavailable())?;
                let suffix = path.strip_prefix(ancestor).map_err(|_| unavailable())?;
                return Ok(canonical.join(suffix));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(unavailable()),
        }
    }
    Err(unavailable())
}

pub(super) fn checked_workspace_path(
    path: &Path,
    lexical_root: &Path,
    root: &Path,
) -> Result<(), WorkspaceUnavailable> {
    checked_absolute_path(path)?;
    let relative = path.strip_prefix(lexical_root).map_err(|_| unavailable())?;
    if canonical_path(path)? != root.join(relative) {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn within(path: &Path, parent: &Path) -> bool {
    let mut parts = path.components();
    parent.components().all(|expected| {
        parts.next().is_some_and(|actual| {
            crate::casefold::casefold(&actual.as_os_str().to_string_lossy())
                == crate::casefold::casefold(&expected.as_os_str().to_string_lossy())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::FolderRefusal;

    #[cfg(windows)]
    #[test]
    fn windows_wire_path_prefix_mapping() {
        use std::path::Path;

        use super::{strip_windows_wire_prefix, windows_wire_path};

        for (canonical, plain) in [
            (r"\\?\C:\root\folder", r"C:\root\folder"),
            (
                r"\\?\UNC\server\share\root\folder",
                r"\\server\share\root\folder",
            ),
        ] {
            assert_eq!(
                strip_windows_wire_prefix(Path::new(canonical)).unwrap(),
                Path::new(plain)
            );
        }
        for unsupported in [r"\\?\Volume{fixture}\root", r"\\.\C:\root", r"C:\root"] {
            assert!(strip_windows_wire_prefix(Path::new(unsupported)).is_err());
        }

        let temp = tempfile::tempdir().expect("temporary workspace");
        let root = temp
            .path()
            .canonicalize()
            .expect("canonical workspace root");
        let child = root.join("child");
        std::fs::create_dir(&child).expect("workspace child");
        let canonical = child.canonicalize().expect("canonical workspace child");
        let plain = windows_wire_path(&canonical, &root).expect("verified wire path");
        assert_eq!(plain.canonicalize().unwrap(), canonical);
        assert!(windows_wire_path(&root, &root).is_err());
        assert!(windows_wire_path(&canonical, &root.join("elsewhere")).is_err());
        assert!(windows_wire_path(&root.join("missing"), &root).is_err());
    }

    #[test]
    fn stale_refusal_after_possible_write_reports_partial_effect() {
        assert_eq!(
            FolderRefusal::Stale.after_possible_change(false),
            FolderRefusal::Stale
        );
        assert_eq!(
            FolderRefusal::Stale.after_possible_change(true),
            FolderRefusal::Changed
        );
    }
}
