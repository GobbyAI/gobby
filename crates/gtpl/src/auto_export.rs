//! The YAML files the agent-definition tools write and remove beside the stored rows
//! (`src/gobby/mcp_proxy/tools/workflows/_auto_export.py`, `_agents.py:28-64,268-279`).
//!
//! A file that cannot be written or removed never changes the tool's answer, as in Python.
//! Python logs a warning there; this crate writes no log, so the failure is silent.

use std::path::{Path, PathBuf};

use gobby_core::json::Json;
use gobby_core::postgres_pool::Pool;
use gobby_core::pyyaml::{KeyOrder, safe_dump};
use gobby_core::workflow_export::{ExportError, ExportKind, ExportName, ExportRoot, ExportScope};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::task::spawn_blocking;

use crate::definition_store::{StoredRow, list_all};
use crate::sync::BUNDLED_TAG;

// The two arguments of the tools that export the row they write. A doc comment here would
// enter those tools' schemas.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ExportArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    project_path: Option<String>,
    #[serde(default)]
    make_template: bool,
}

/// `auto_export_definition` (`_auto_export.py:76-151`): writes the stored row under the Gobby
/// home for a template, and under the project otherwise. The row stays unexported when its
/// endpoint token is not a plain reference, when a bundled definition has its name, when the
/// project lies in the Gobby source tree, and when the call names no destination.
pub(crate) async fn export(pool: &Pool, home: &Path, row: &StoredRow, args: ExportArgs) {
    let project = args.project_path.filter(|path| !path.is_empty());
    if (project.is_none() && !args.make_template) || !exportable(row.body.get("api_token")) {
        return;
    }
    let Ok(rows) = list_all(pool, None, false).await else {
        return;
    };
    if rows
        .iter()
        .any(|other| other.name == row.name && tagged(other, BUNDLED_TAG))
    {
        return;
    }
    // `write_agent_template` (`template_writer.py:79-97`): the type first, then the body.
    let mut document = Map::new();
    document.insert("type".to_owned(), Value::from("agent"));
    document.extend(row.body.clone());
    let yaml = safe_dump(&Json::from(&Value::Object(document)), KeyOrder::Insertion);
    let (name, home) = (row.name.clone(), home.to_owned());
    let project = project.map(PathBuf::from);
    let write = move || {
        if project.as_deref().is_some_and(in_source_tree) {
            return Ok(());
        }
        let name = ExportName::new(&name)?;
        let scope = match &project {
            Some(project) if !args.make_template => ExportScope::Project(project),
            _ => ExportScope::Global(&home),
        };
        ExportRoot::hold(scope, ExportKind::Agent)?.replace(&name, yaml.as_bytes())?;
        Ok::<(), ExportError>(())
    };
    let _ = spawn_blocking(write).await;
}

/// `_agents.py:268-276`: removes the Gobby home's file of a deleted row tagged `user`. The
/// delete tool takes no project, so a project's file stays.
pub(crate) async fn remove(home: &Path, row: &StoredRow) {
    if !tagged(row, "user") {
        return;
    }
    let (name, home) = (row.name.clone(), home.to_owned());
    let unlink = move || {
        let name = ExportName::new(&name)?;
        // Holding the folder would create it.
        let folder = home.join("workflows").join(ExportKind::Agent.directory());
        if !folder.is_dir() {
            return Ok(());
        }
        let root = ExportRoot::hold(ExportScope::Global(&home), ExportKind::Agent)?;
        if let Some(file) = root.observe(&name)? {
            root.unlink_checked(file)?;
        }
        Ok::<(), ExportError>(())
    };
    let _ = spawn_blocking(unlink).await;
}

fn tagged(row: &StoredRow, tag: &str) -> bool {
    row.tags.iter().flatten().any(|stored| stored == tag)
}

/// `require_exportable_endpoint_token` (`_auto_export.py:46-54`): an absent or empty token, or
/// a whole `${NAME}` reference with no default. Python also lets through a stored token that is
/// not text; that one is refused here.
fn exportable(token: Option<&Value>) -> bool {
    let token = match token {
        None | Some(Value::Null) => return true,
        Some(Value::String(token)) => token.as_str(),
        Some(_) => return false,
    };
    let name = token
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'));
    token.is_empty()
        || name.is_some_and(|name| {
            !name.is_empty()
                && !name.starts_with(|first: char| first.is_ascii_digit())
                && name
                    .chars()
                    .all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
        })
}

/// `is_dev_mode` (`utils/dev.py:43-85`): whether `path` is, or lies under, a checkout of the
/// Gobby source, whose definitions are edited in place. The folder of bundled definitions alone
/// marks one: Python also reads the project file, which is the caller's and could be anything.
pub fn in_source_tree(path: &Path) -> bool {
    std::path::absolute(path).is_ok_and(|path| {
        path.ancestors()
            .any(|folder| folder.join("src/gobby/install/shared").is_dir())
    })
}
