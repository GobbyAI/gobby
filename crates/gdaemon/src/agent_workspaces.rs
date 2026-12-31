//! Definition workspace binding.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceRebind, WorkspaceUnavailable,
};
use gobby_agents::workspaces::spawn_grants::{
    SpawnWorkspaceGrants, SpawnWorkspaceRequest, local_spawn_workspace,
};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::merge_variables_in;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::front_door::admission::agent::LIVE_SESSION_STATUSES;

pub(crate) mod folders;
pub mod routed;

use folders::{
    FolderBinding, bind_folder, canonical_path, checked_absolute_path, checked_workspace_path,
    directory_exists, hub_project_anchor, prepare_hub_project, within,
};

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
        let (project_dir, git_dir) = prepare_hub_project(&self.root, project_id, &name)?;
        if !valid_component(definition, false) {
            return Err(unavailable());
        }
        if request.persistent {
            let current = project_dir.join(definition).join("current");
            let current_text = current.to_str().ok_or_else(unavailable)?;
            lock_persistent(
                tx,
                request,
                project_id,
                definition,
                Some(current_text),
                None,
            )
            .await?;
        }
        // Keep the folder operation on the caller's task while its lock is held.
        bind_folder(
            &self.root,
            &project_dir,
            &git_dir,
            &FolderBinding {
                project_id,
                project_name: &name,
                definition,
                session_id: &request.session_id,
                seq: request.seq_num.into(),
                persistent: request.persistent,
                fence: None,
            },
        )?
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
    registered_name(tx, project_id)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)
}

/// The project's folder name under its workspace lock, or `None` when the project is not
/// registered or its name cannot anchor a folder.
async fn registered_name(
    tx: &Transaction<'_>,
    project_id: Uuid,
) -> Result<Option<String>, TransactionError> {
    let lock = format!("workspace-project:{project_id}");
    tx.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&lock])
        .await?;
    let Some(row) = tx
        .query_opt("SELECT name FROM projects WHERE id = $1", &[&project_id])
        .await?
    else {
        return Ok(None);
    };
    let name: String = row.try_get(0)?;
    if !valid_project_name(&name) {
        return Ok(None);
    }
    let collision = tx
        .query_opt(
            "SELECT 1 FROM projects WHERE lower(name) = lower($1) AND id <> $2 LIMIT 1",
            &[&name, &project_id],
        )
        .await?;
    Ok(collision.is_none().then_some(name))
}

/// The project's workspace folder under `root`, holding its ownership receipt: the receipt is
/// written when neither it nor the folder exists. `None` where Python's
/// `workspace_project_name` refuses the name or the folder; an error is a failed read or write.
pub(crate) async fn project_anchor(
    tx: &Transaction<'_>,
    root: &Path,
    project_id: Uuid,
) -> Result<Option<PathBuf>, WorkspaceUnavailable> {
    let name = registered_name(tx, project_id)
        .await
        .map_err(|_| unavailable())?;
    name.map_or(Ok(None), |name| hub_project_anchor(root, project_id, &name))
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

async fn lock_persistent(
    tx: &Transaction<'_>,
    request: &DefinitionBindingRequest,
    project_id: Uuid,
    definition: &str,
    current: Option<&str>,
    machine: Option<Uuid>,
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
             AND ($6::uuid IS NULL OR s.machine_id = $6) \
             AND v.variables ->> '_agent_workspace_dir' IS NOT NULL \
             AND (v.variables ->> '_agent_type' = $4 \
                  OR v.variables ->> '_agent_workspace_dir' = $5) LIMIT 1",
            &[
                &project_id,
                &session_id,
                &&LIVE_SESSION_STATUSES[..],
                &definition,
                &current,
                &machine,
            ],
        )
        .await
        .map_err(|_| unavailable())?;
    if live.is_some() {
        return Err(unavailable());
    }
    Ok(())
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

pub(crate) fn verified_checkout(path: PathBuf) -> Result<Option<PathBuf>, WorkspaceUnavailable> {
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
