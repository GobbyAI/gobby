//! Read the inventory stored by the external backend without opening a connection.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::Pool;
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ServerRow, write::CachedTool};
use crate::mcp::confined_lists::{ExternalServer, ExternalToolSource};

/// The confined gateway reads the same cached briefs without a discovery path.
pub(in crate::mcp) struct RegistryTools(pub Arc<Pool>);

impl ExternalToolSource for RegistryTools {
    fn rows(&self) -> BoxFut<'_, Result<Vec<ExternalServer>>> {
        Box::pin(brief_rows(&self.0, None))
    }
}

pub(in crate::mcp) async fn brief_rows(
    pool: &Pool,
    project: Option<Uuid>,
) -> Result<Vec<ExternalServer>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT s.id, s.project_id, s.name, s.enabled, s.runtime_hook,
                    t.name, t.description
             FROM mcp_servers s LEFT JOIN tools t ON t.mcp_server_id = s.id AND s.enabled
             WHERE $1::uuid IS NULL OR s.project_id IN ($1, $2::text::uuid)
             ORDER BY t.name COLLATE \"C\"",
            &[&project, &GLOBAL_PROJECT_ID],
        )
        .await
        .context("read external MCP tool briefs")?;
    let mut servers = BTreeMap::new();
    for row in rows {
        let id: Uuid = row.try_get(0)?;
        let project: Uuid = row.try_get(1)?;
        let project = project.to_string();
        let server = ExternalServer {
            project_id: (project != GLOBAL_PROJECT_ID).then_some(project),
            name: row.try_get(2)?,
            enabled: row.try_get(3)?,
            tools: Vec::new(),
        };
        let server = servers.entry(id).or_insert(server);
        let runtime_hook: Option<&str> = row.try_get(4)?;
        if let Some(name) = row.try_get::<_, Option<&str>>(5)?
            && visible_tool(runtime_hook, name)
        {
            server.tools.push(brief(name, row.try_get(6)?));
        }
    }
    Ok(servers.into_values().collect())
}

pub(in crate::mcp) struct Snapshot {
    pub revision: String,
    pub populated: bool,
    pub tools: Vec<CachedTool>,
}

pub(in crate::mcp) async fn cached(pool: &Pool, row: &ServerRow) -> Result<Option<Snapshot>> {
    let client = pool.get().await?;
    let tools = client
        .query(
            "SELECT s.updated_at::text, s.runtime_hook, t.name, t.description, t.input_schema
             FROM mcp_servers s LEFT JOIN tools t ON s.id = t.mcp_server_id
             WHERE s.id = $1 AND s.project_id = $2 AND s.name = $3 AND s.enabled
             ORDER BY t.name COLLATE \"C\"",
            &[&row.id, &row.project_id, &row.name],
        )
        .await
        .context("read stored inventory for an external MCP server")?;
    let Some(server) = tools.first() else {
        return Ok(None);
    };
    let mut snapshot = Snapshot {
        revision: server.try_get(0)?,
        populated: false,
        tools: Vec::new(),
    };
    for tool in tools {
        let Some(name) = tool.try_get::<_, Option<String>>(2)? else {
            continue;
        };
        snapshot.populated = true;
        let hook: Option<&str> = tool.try_get(1)?;
        if !visible_tool(hook, &name) {
            continue;
        }
        let mut input_schema: Option<Value> = tool.try_get(4)?;
        if let Some(schema) = input_schema.as_mut() {
            *schema =
                gobby_workflows::templates::clean_untrusted_value(schema, false, false, true)?.0;
        }
        if hook == Some("loopback_browser")
            && let Some(schema) = input_schema.as_mut()
        {
            filter_host_paths(schema);
        }
        snapshot.tools.push(CachedTool {
            name,
            description: tool.try_get::<_, Option<&str>>(3)?.map(clean_description),
            input_schema,
        });
    }
    Ok(Some(snapshot))
}

pub(in crate::mcp) fn brief(name: &str, description: Option<&str>) -> Value {
    let text = clean_description(description.unwrap_or_default());
    let mut characters = text.char_indices();
    let brief = match (characters.nth(99), characters.next()) {
        (Some((end, _)), Some(_)) => format!("{}…", &text[..end]),
        _ => text,
    };
    json!({"name": name, "brief": brief})
}

fn clean_description(text: &str) -> String {
    gobby_core::invisible_unicode::strip_invisible_unicode(text).0
}

fn visible_tool(runtime_hook: Option<&str>, name: &str) -> bool {
    runtime_hook != Some("loopback_browser")
        || !matches!(
            name,
            "browser_run_code" | "browser_file_upload" | "upload_file" | "take_memory_snapshot"
        )
}

fn filter_host_paths(schema: &mut Value) {
    const HOST_PATHS: [&str; 6] = [
        "requestFilePath",
        "responseFilePath",
        "filePath",
        "path",
        "filename",
        "outputDirPath",
    ];
    if let Some(values) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for key in HOST_PATHS {
            values.remove(key);
        }
    }
    if let Some(values) = schema.get_mut("required").and_then(Value::as_array_mut) {
        values.retain(|value| {
            !value
                .as_str()
                .is_some_and(|name| HOST_PATHS.contains(&name))
        });
    }
}
