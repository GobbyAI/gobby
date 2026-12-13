//! Definition workspace binding.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceRebind, WorkspaceUnavailable,
};
use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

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
        if request.persistent || self.root.to_str().is_none() {
            return Err(unavailable());
        }
        let project_id = Uuid::parse_str(&request.project_id).map_err(|_| unavailable())?;
        let name = project_name(tx, project_id).await?;
        let project_dir = prepare_project(&self.root, project_id, &name)?;
        let definition = request
            .definition
            .as_ref()
            .map(|pin| pin.identity.name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("default");
        if !valid_component(definition, false) {
            return Err(unavailable());
        }
        let folder = project_dir
            .join(definition)
            .join(format!("session-{}", request.seq_num));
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
    let mut uuid_digits = name.bytes().filter(|byte| *byte != b'-');
    if !valid_component(&name, true)
        || name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("git"))
        || (uuid_digits.clone().count() == 32 && uuid_digits.all(|byte| byte.is_ascii_hexdigit()))
    {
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

fn valid_component(name: &str, allow_initial_underscore: bool) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|byte| {
        byte.is_ascii_alphanumeric() || (allow_initial_underscore && byte == b'_')
    }) && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn prepare_project(
    root: &Path,
    project_id: Uuid,
    name: &str,
) -> Result<PathBuf, WorkspaceUnavailable> {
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
        save_receipt(&git_dir, &marker, &expected)?;
    } else if recorded != expected {
        return Err(unavailable());
    }
    Ok(project_dir)
}

fn directory_exists(path: &Path) -> Result<bool, WorkspaceUnavailable> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        _ => Err(unavailable()),
    }
}

fn save_receipt(dir: &Path, path: &Path, receipt: &Value) -> Result<(), WorkspaceUnavailable> {
    fs::create_dir_all(dir).map_err(|_| unavailable())?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|_| unavailable())?;
    serde_json::to_writer(&mut temp, receipt).map_err(|_| unavailable())?;
    temp.as_file().sync_all().map_err(|_| unavailable())?;
    temp.persist(path).map_err(|_| unavailable())?;
    fs::File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(|_| unavailable())
}

fn unavailable() -> WorkspaceUnavailable {
    WorkspaceUnavailable {
        reason: "The agent workspace is unavailable".into(),
    }
}
