//! Definition workspace binding.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceRebind, WorkspaceUnavailable,
};
use gobby_agents::workspaces::spawn_grants::{
    SpawnWorkspaceGrants, SpawnWorkspaceRequest, local_spawn_workspace,
};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::merge_variables_in;
use regex::Regex;
use serde_json::{Map, Number, Value, json};
use uuid::Uuid;

use crate::front_door::admission::agent::LIVE_SESSION_STATUSES;

/// Binds a session's definition workspace under the supplied root.
pub struct AgentWorkspaceBinding {
    root: PathBuf,
}

impl AgentWorkspaceBinding {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root: root
                .components()
                .filter(|component| *component != Component::CurDir)
                .collect(),
        }
    }

    async fn bind(
        &self,
        tx: &Transaction<'_>,
        request: &DefinitionBindingRequest,
    ) -> Result<String, WorkspaceUnavailable> {
        if self.root.to_str().is_none() {
            return Err(unavailable());
        }
        let project_id = Uuid::parse_str(&request.project_id).map_err(|_| unavailable())?;
        let definition = request
            .definition
            .as_ref()
            .map(|pin| pin.identity.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("default");
        if request.persistent && !valid_component(definition, false) {
            return Err(unavailable());
        }
        let name = project_name(tx, project_id).await?;
        let (project_dir, git_dir) = prepare_project(&self.root, project_id, &name)?;
        if !valid_component(definition, false) {
            return Err(unavailable());
        }
        let definition_dir = project_dir.join(definition);
        if request.persistent {
            let current = definition_dir.join("current");
            let current_text = current.to_str().ok_or_else(unavailable)?;
            lock_persistent(tx, request, project_id, definition, current_text).await?;
            // Keep filesystem operations on the caller's task while its lock is held.
            directory_exists(&self.root)?;
            directory_exists(&project_dir)?;
            directory_exists(&git_dir)?;
            let metadata = git_dir
                .join("workspace-owners")
                .join(format!("{definition}.json"));
            bind_persistent(&current, &definition_dir, &metadata, request)?;
            return Ok(current_text.to_owned());
        }
        let folder = definition_dir.join(format!("session-{}", request.seq_num));
        for path in folder.ancestors() {
            directory_exists(path)?;
            if path == self.root {
                break;
            }
        }
        fs::create_dir_all(&folder).map_err(|_| unavailable())?;
        folder
            .into_os_string()
            .into_string()
            .map_err(|_| unavailable())
    }
}

impl DefinitionWorkspaceBinding for AgentWorkspaceBinding {
    type Receipt = ();

    fn bind_unchanged<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<String, WorkspaceUnavailable>> {
        Box::pin(self.bind(tx, request))
    }

    fn rebind<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<WorkspaceRebind<Self::Receipt>, WorkspaceUnavailable>> {
        Box::pin(async move {
            let dir = self.bind(tx, request).await?;
            Ok(WorkspaceRebind { receipt: (), dir })
        })
    }

    fn rollback(&self, (): Self::Receipt) -> BoxFut<'_, Result<(), WorkspaceUnavailable>> {
        Box::pin(async { Ok(()) })
    }
}

async fn project_name(
    tx: &Transaction<'_>,
    project_id: Uuid,
) -> Result<String, WorkspaceUnavailable> {
    let lock = format!("workspace-project:{project_id}");
    tx.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&lock])
        .await
        .map_err(|_| unavailable())?;
    let name: String = tx
        .query_opt("SELECT name FROM projects WHERE id = $1", &[&project_id])
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?
        .try_get(0)
        .map_err(|_| unavailable())?;
    if !valid_project_name(&name) {
        return Err(unavailable());
    }
    let collision = tx
        .query_opt(
            "SELECT 1 FROM projects WHERE lower(name) = lower($1) AND id <> $2 LIMIT 1",
            &[&name, &project_id],
        )
        .await
        .map_err(|_| unavailable())?;
    if collision.is_some() {
        return Err(unavailable());
    }
    Ok(name)
}

pub(crate) fn valid_project_name(name: &str) -> bool {
    let mut uuid_digits = name.bytes().filter(|byte| *byte != b'-');
    valid_component(name, true)
        && !name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("git"))
        && !(uuid_digits.clone().count() == 32 && uuid_digits.all(|byte| byte.is_ascii_hexdigit()))
}

pub(crate) fn valid_component(name: &str, allow_initial_underscore: bool) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|byte| {
        byte.is_ascii_alphanumeric() || (allow_initial_underscore && byte == b'_')
    }) && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn prepare_project(
    root: &Path,
    project_id: Uuid,
    name: &str,
) -> Result<(PathBuf, PathBuf), WorkspaceUnavailable> {
    let project_dir = root.join(name);
    let git_dir = root.join(format!("{name}.git"));
    directory_exists(root)?;
    let project_exists = directory_exists(&project_dir)?;
    directory_exists(&git_dir)?;

    let marker = git_dir.join("workspace-project.json");
    let expected = json!({"project_id": project_id.to_string(), "name": name});
    let recorded = match fs::symlink_metadata(&marker) {
        Ok(metadata) if metadata.is_file() => {
            let bytes = fs::read(&marker).map_err(|_| unavailable())?;
            serde_json::from_slice::<Value>(&bytes).map_err(|_| unavailable())?
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Value::Null,
        _ => return Err(unavailable()),
    };
    if recorded.is_null() && !project_exists {
        save_workspace_json(&git_dir, &marker, &expected)?;
    } else if recorded != expected {
        return Err(unavailable());
    }
    Ok((project_dir, git_dir))
}

async fn lock_persistent(
    tx: &Transaction<'_>,
    request: &DefinitionBindingRequest,
    project_id: Uuid,
    definition: &str,
    current: &str,
) -> Result<(), WorkspaceUnavailable> {
    let session_id = Uuid::parse_str(&request.session_id).map_err(|_| unavailable())?;
    let lock = format!("persistent-workspace:{project_id}:{definition}");
    tx.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&lock])
        .await
        .map_err(|_| unavailable())?;
    let live = tx
        .query_opt(
            "SELECT 1 FROM sessions s JOIN session_variables v ON v.session_id = s.id \
             WHERE s.project_id = $1 AND s.id <> $2 AND s.status = ANY($3) \
             AND v.variables ->> '_agent_workspace_dir' IS NOT NULL \
             AND (v.variables ->> '_agent_type' = $4 \
                  OR v.variables ->> '_agent_workspace_dir' = $5) LIMIT 1",
            &[
                &project_id,
                &session_id,
                &&LIVE_SESSION_STATUSES[..],
                &definition,
                &current,
            ],
        )
        .await
        .map_err(|_| unavailable())?;
    if live.is_some() {
        return Err(unavailable());
    }
    Ok(())
}

fn bind_persistent(
    current: &Path,
    folder: &Path,
    metadata: &Path,
    request: &DefinitionBindingRequest,
) -> Result<(), WorkspaceUnavailable> {
    let owners = metadata.parent().ok_or_else(unavailable)?;
    directory_exists(owners)?;
    let mut state = read_ownership(metadata)?;
    let mut owner = truthy(state.get("owner")).map(owner_id).transpose()?;
    let mut seq = state.get("seq").map(sequence).transpose()?;
    let history = folder.join("history");
    directory_exists(folder)?;
    directory_exists(&history)?;
    directory_exists(current)?;

    if let Some(pending) = truthy(state.get("pending")) {
        let archive = pending
            .get("archive")
            .and_then(Value::as_str)
            .filter(|name| archive_name(name))
            .ok_or_else(unavailable)?;
        let next_owner = owner_id(pending.get("owner").ok_or_else(unavailable)?)?;
        let next_seq = sequence(pending.get("seq").ok_or_else(unavailable)?)?;
        finish_rotation(folder, current, &history, archive)?;
        state = Map::from_iter([
            ("owner".into(), json!(next_owner)),
            ("seq".into(), json!(next_seq)),
        ]);
        save_workspace_json(owners, metadata, &json!(state))?;
        owner = state.get("owner").and_then(Value::as_str);
        seq = state.get("seq").and_then(Value::as_number);
    }

    fs::create_dir_all(folder).map_err(|_| unavailable())?;
    migrate_legacy(folder, &history)?;
    if owner == Some(request.session_id.as_str()) {
        return fs::create_dir_all(current).map_err(|_| unavailable());
    }
    if directory_exists(current)? {
        if owner.is_some() {
            let name = format!("session-{}", seq.ok_or_else(unavailable)?);
            if !archive_name(&name) {
                return Err(unavailable());
            }
            preserve_previous_archive(&history, &name)?;
            state.insert(
                "pending".into(),
                json!({"archive": name, "owner": request.session_id, "seq": request.seq_num}),
            );
            save_workspace_json(owners, metadata, &Value::Object(state))?;
            finish_rotation(folder, current, &history, &name)?;
        } else if directory_has_entries(current)? {
            return Err(unavailable());
        }
    }
    fs::create_dir_all(current).map_err(|_| unavailable())?;
    save_workspace_json(
        owners,
        metadata,
        &json!({"owner": request.session_id, "seq": request.seq_num}),
    )
}

fn read_ownership(path: &Path) -> Result<Map<String, Value>, WorkspaceUnavailable> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            let bytes = fs::read(path).map_err(|_| unavailable())?;
            serde_json::from_slice(&bytes).map_err(|_| unavailable())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Map::new()),
        _ => Err(unavailable()),
    }
}

fn owner_id(value: &Value) -> Result<&str, WorkspaceUnavailable> {
    value
        .as_str()
        .filter(|owner| !owner.is_empty())
        .ok_or_else(unavailable)
}

fn sequence(value: &Value) -> Result<&Number, WorkspaceUnavailable> {
    value
        .as_number()
        .filter(|seq| seq.is_i64() || seq.is_u64())
        .ok_or_else(unavailable)
}

fn truthy(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    })
}

fn archive_name(name: &str) -> bool {
    static PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\Asession-\d+\z").expect("valid archive pattern"));
    PATTERN.is_match(name)
}

fn preserve_previous_archive(history: &Path, name: &str) -> Result<(), WorkspaceUnavailable> {
    let archive = history.join(name);
    if directory_exists(&archive)? {
        for suffix in 1..=u64::MAX {
            let candidate = history.join(format!("{name}.{suffix}"));
            if !path_exists(&candidate)? {
                fs::rename(&archive, candidate).map_err(|_| unavailable())?;
                return sync_directory(history);
            }
        }
        return Err(unavailable());
    }
    Ok(())
}

fn finish_rotation(
    folder: &Path,
    current: &Path,
    history: &Path,
    name: &str,
) -> Result<(), WorkspaceUnavailable> {
    let archive = history.join(name);
    let current_exists = directory_exists(current)?;
    if directory_exists(&archive)? {
        if current_exists && directory_has_entries(current)? {
            return Err(unavailable());
        }
    } else if current_exists {
        fs::create_dir_all(history).map_err(|_| unavailable())?;
        fs::rename(current, archive).map_err(|_| unavailable())?;
    } else {
        return Err(unavailable());
    }
    sync_directory(history)?;
    fs::create_dir_all(current).map_err(|_| unavailable())?;
    sync_directory(folder)
}

fn migrate_legacy(folder: &Path, history: &Path) -> Result<(), WorkspaceUnavailable> {
    let mut entries = fs::read_dir(folder)
        .map_err(|_| unavailable())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| unavailable())?;
    entries.sort_unstable();
    for legacy in entries {
        let Some(name) = legacy
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| archive_name(name))
        else {
            continue;
        };
        let file_type = fs::symlink_metadata(&legacy)
            .map_err(|_| unavailable())?
            .file_type();
        if file_type.is_symlink() && legacy.is_dir() {
            return Err(unavailable());
        }
        if file_type.is_dir() {
            let archive = history.join(name);
            if path_exists(&archive)? {
                return Err(unavailable());
            }
            fs::create_dir_all(history).map_err(|_| unavailable())?;
            fs::rename(legacy, archive).map_err(|_| unavailable())?;
            sync_directory(history)?;
            sync_directory(folder)?;
        }
    }
    Ok(())
}

fn directory_has_entries(path: &Path) -> Result<bool, WorkspaceUnavailable> {
    fs::read_dir(path)
        .and_then(|mut entries| entries.next().transpose())
        .map(|entry| entry.is_some())
        .map_err(|_| unavailable())
}

fn path_exists(path: &Path) -> Result<bool, WorkspaceUnavailable> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(unavailable()),
    }
}

fn directory_exists(path: &Path) -> Result<bool, WorkspaceUnavailable> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        _ => Err(unavailable()),
    }
}

fn save_workspace_json(dir: &Path, path: &Path, value: &Value) -> Result<(), WorkspaceUnavailable> {
    fs::create_dir_all(dir).map_err(|_| unavailable())?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|_| unavailable())?;
    serde_json::to_writer(&mut temp, value).map_err(|_| unavailable())?;
    temp.as_file().sync_all().map_err(|_| unavailable())?;
    temp.persist(path).map_err(|_| unavailable())?;
    sync_directory(dir)
}

fn sync_directory(path: &Path) -> Result<(), WorkspaceUnavailable> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|_| unavailable())
}

fn unavailable() -> WorkspaceUnavailable {
    WorkspaceUnavailable {
        reason: "The agent workspace is unavailable".into(),
    }
}

impl AgentWorkspaceBinding {
    /// Bind the admitted fresh seat and return its launch-time workspace grants.
    /// Commit the caller's transaction before passing these grants to a launcher.
    pub async fn bind_spawn(
        &self,
        tx: &Transaction<'_>,
        request: &SpawnWorkspaceRequest<'_>,
    ) -> Result<SpawnWorkspaceGrants, WorkspaceUnavailable> {
        checked_absolute_path(&self.root)?;
        let mut binding = request.binding.clone();
        let session = Uuid::parse_str(&binding.session_id).map_err(|_| unavailable())?;
        let project = Uuid::parse_str(&binding.project_id).map_err(|_| unavailable())?;
        let location = local_spawn_workspace(tx, request, session, project)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        let definition = binding
            .definition
            .as_ref()
            .map(|pin| pin.identity.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("default");
        binding.persistent &= definition != "default";

        let seat = PathBuf::from(self.bind(tx, &binding).await?);
        let project_dir = seat.ancestors().nth(2).ok_or_else(unavailable)?;
        let root = self.root.canonicalize().map_err(|_| unavailable())?;
        checked_workspace_path(&seat, &self.root, &root)?;
        let mut writes = vec![seat.clone()];
        let mut extra_write_paths = Vec::new();
        for path in request.extra_write_paths {
            checked_absolute_path(path)?;
            let canonical = canonical_path(path)?;
            if within(&canonical, &root) || within(path, &self.root) {
                continue;
            }
            if within(&root, &canonical) {
                return Err(unavailable());
            }
            push_unique(&mut extra_write_paths, path.clone());
        }

        let mut external_checkout = None;
        if let Some(path) = location.checkout {
            let checkout = tokio::task::spawn_blocking(move || verified_checkout(path))
                .await
                .map_err(|_| unavailable())??;
            if let Some(checkout) = checkout {
                if let Ok(relative) = checkout.strip_prefix(&root) {
                    let path = self.root.join(relative);
                    if path != seat && seat.starts_with(&path) {
                        return Err(unavailable());
                    }
                    checked_workspace_path(&path, &self.root, &root)?;
                    push_unique(&mut writes, path);
                } else if !within(&checkout, &root)
                    && !within(&root, &checkout)
                    && request.allow_external_checkout
                {
                    external_checkout = Some(checkout);
                }
            }
        }

        let reads = if request.read_all_workspaces {
            vec![self.root.clone()]
        } else {
            let mut reads = writes.clone();
            let readme = project_dir.join("README.md");
            checked_workspace_path(&readme, &self.root, &root)?;
            reads.push(readme);
            if binding.persistent {
                let history = seat.with_file_name("history");
                match fs::symlink_metadata(&history) {
                    Ok(metadata) if metadata.is_dir() => {
                        checked_workspace_path(&history, &self.root, &root)?;
                        reads.push(history);
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(_) => return Err(unavailable()),
                }
            }
            reads
        };

        for path in &writes {
            push_unique(&mut extra_write_paths, path.clone());
        }
        if let Some(checkout) = external_checkout {
            push_unique(&mut extra_write_paths, checkout);
        }
        if request.allow_managed_binaries {
            let bins = self.root.parent().ok_or_else(unavailable)?.join("bin");
            checked_absolute_path(&bins)?;
            directory_exists(&bins)?;
            fs::create_dir_all(&bins).map_err(|_| unavailable())?;
            push_unique(&mut extra_write_paths, bins);
        }

        let delta = Map::from_iter([
            ("_agent_workspace_dir".into(), json!(seat)),
            ("_agent_workspace_epic_dir".into(), Value::Null),
            (
                "_agent_workspace_persistent".into(),
                json!(binding.persistent),
            ),
            ("_agent_workspace_definition".into(), json!(definition)),
            ("_agent_workspace_injected".into(), Value::Bool(false)),
        ]);
        merge_variables_in(tx, session, &delta)
            .await
            .map_err(|_| unavailable())?;
        Ok(SpawnWorkspaceGrants {
            reads,
            writes,
            extra_write_paths,
        })
    }
}

fn checked_absolute_path(path: &Path) -> Result<(), WorkspaceUnavailable> {
    let text = path.to_str().ok_or_else(unavailable)?;
    if !path.is_absolute()
        || text.contains(['*', '?', '[', '{'])
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(unavailable());
    }
    Ok(())
}

fn canonical_path(path: &Path) -> Result<PathBuf, WorkspaceUnavailable> {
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

fn checked_workspace_path(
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

fn within(path: &Path, parent: &Path) -> bool {
    let mut parts = path.components();
    parent.components().all(|expected| {
        parts.next().is_some_and(|actual| {
            crate::casefold::casefold(&actual.as_os_str().to_string_lossy())
                == crate::casefold::casefold(&expected.as_os_str().to_string_lossy())
        })
    })
}

fn verified_checkout(path: PathBuf) -> Result<Option<PathBuf>, WorkspaceUnavailable> {
    checked_absolute_path(&path)?;
    let canonical = match path.canonicalize() {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unavailable()),
    };
    if canonical != path || !fs::metadata(&path).map_err(|_| unavailable())?.is_dir() {
        return Ok(None);
    }
    let result = run_git(
        &path,
        &["rev-parse".into(), "--show-toplevel".into()],
        None,
        Duration::from_secs(3),
    )
    .map_err(|_| unavailable())?;
    if result.status != GitExit::Code(0) {
        return Ok(None);
    }
    let toplevel = std::str::from_utf8(&result.stdout).map_err(|_| unavailable())?;
    let toplevel = Path::new(toplevel.trim_end_matches(['\r', '\n']));
    Ok((toplevel.canonicalize().map_err(|_| unavailable())? == path).then_some(path))
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}
