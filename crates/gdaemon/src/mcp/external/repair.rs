//! Load a declared response schema for a successful native tool reply.

use gobby_runtime::probe::tls::trusted;
use reqwest::{Client, Url, redirect};
use tokio::io::AsyncReadExt;

use super::*;
use crate::mcp::registry::output_repair::{OutputValidation, SchemaIndex, repair_reply};

impl ExternalBackend {
    pub(super) async fn repair_output(
        &self,
        row: &ServerRow,
        tool: &str,
        reply: McpReply,
        deadline: Instant,
    ) -> McpReply {
        let McpReply::Ok { result, .. } = &reply else {
            return reply;
        };
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return reply;
        }
        let Some(values) = row.template_values.as_ref() else {
            return reply;
        };
        let mode = OutputValidation::from_instance_values(values);
        if !matches!(mode, OutputValidation::Repair(_)) {
            return reply;
        }
        let Ok(Some(index)) = timeout_at(deadline, self.schema_index(row, values)).await else {
            return reply;
        };
        repair_reply(reply, McpOp::CallTool, tool, mode, Some(&index))
    }

    async fn schema_index(&self, row: &ServerRow, values: &Value) -> Option<SchemaIndex> {
        let (path, url) = (source(values, "spec_path"), source(values, "spec_url"));
        if path.is_none() && url.is_none() {
            return None;
        }
        let template = row.template_id?;
        let conn = self.db.get().await.ok()?;
        conn.query_opt(
            "SELECT 1 FROM mcp_servers s JOIN mcp_server_templates t ON t.id = s.template_id
             WHERE s.id = $1 AND s.project_id = $2 AND s.enabled AND s.template_values = $3
               AND t.id = $4 AND t.enabled AND t.project_id IN ($2, $5::text::uuid)
               AND t.definition -> 'output_repair' = 'true'::jsonb",
            &[
                &row.id,
                &row.project_id,
                &values,
                &template,
                &GLOBAL_PROJECT_ID,
            ],
        )
        .await
        .ok()??;
        drop(conn);

        let bytes = if let Some(path) = path {
            read_path(Path::new(path)).await?
        } else {
            fetch_url(url?).await?
        };
        // Do not log parsing errors: even a diagnostic excerpt may disclose the document.
        let document = tokio::task::spawn_blocking(move || {
            let text = std::str::from_utf8(&bytes).ok()?;
            let value = serde_json::from_str(text).ok().or_else(|| {
                gobby_templates::decode_definition_yaml_bounded(text, REQUEST_MAX_BYTES).ok()
            })?;
            value.is_object().then(|| SchemaIndex::new(value))
        })
        .await
        .ok()??;
        Some(document)
    }
}

fn source<'a>(values: &'a Value, key: &str) -> Option<&'a str> {
    values
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

async fn read_path(path: &Path) -> Option<Vec<u8>> {
    if !path.is_absolute() || !tokio::fs::symlink_metadata(path).await.ok()?.is_file() {
        return None;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(path).await.ok()?;
    if !file.metadata().await.ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(REQUEST_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    (bytes.len() <= REQUEST_MAX_BYTES).then_some(bytes)
}

async fn fetch_url(source: &str) -> Option<Vec<u8>> {
    let url = Url::parse(source).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let client = trusted(Client::builder())
        .ok()?
        .redirect(redirect::Policy::none())
        .build()
        .ok()?;
    let mut reply = client.get(url).send().await.ok()?.error_for_status().ok()?;
    if !reply.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = reply.chunk().await.ok()? {
        if chunk.len() > REQUEST_MAX_BYTES - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}
