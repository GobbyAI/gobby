use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::sync::LazyLock;

use fancy_regex::Regex;
use gobby_core::postgres_pool::{Pool, Savepoint};
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Row, Transaction};

use crate::agent_model::python::{repr, strip};
use crate::rule_digest::canonical_rule_json;
use crate::sync::revisions::pool_database_error;

use super::model::{Config, SECRET_REF_PREFIX, Template, TextMap, string_map, strings};
use super::{
    BUNDLED_TAG, GLOBAL_PROJECT_ID, McpTemplateRefreshError, McpTemplateRefreshReport,
    McpTemplateSyncReport, db_error,
};

struct Instance {
    transport: String,
    url: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<TextMap>,
    headers: Option<TextMap>,
    connect_timeout: f64,
    runtime_hook: Option<String>,
    values: Option<String>,
}

impl Instance {
    fn read(row: Row) -> Result<Self, String> {
        let args = stored_json(row.get(3), "args", strings)?;
        let env = stored_json(row.get(4), "env", string_map)?;
        let headers = stored_json(row.get(5), "headers", string_map)?;
        Ok(Self {
            transport: row.get(0),
            url: row.get(1),
            command: row.get(2),
            args,
            env,
            headers,
            connect_timeout: row.get::<_, Option<f64>>(6).unwrap_or(30.0),
            runtime_hook: row.get(7),
            values: row.get(8),
        })
    }

    fn inverted_values(&self, template: &Template) -> TextMap {
        let args = self.args.as_deref().unwrap_or_default();
        template
            .params
            .iter()
            .filter_map(|param| {
                let value = param
                    .env
                    .as_ref()
                    .filter(|key| !key.is_empty())
                    .and_then(|key| self.env.as_ref()?.get(key));
                let value = value.or_else(|| {
                    let flag = param.arg_flag.as_ref().filter(|flag| !flag.is_empty())?;
                    let index = args.iter().position(|arg| arg == flag)?;
                    args.get(index + 1)
                })?;
                Some((param.name.clone(), value.clone()))
            })
            .collect()
    }

    fn runtime_diff(&self, config: &Config) -> Option<&'static str> {
        [
            ("transport", self.transport != config.transport),
            ("url", self.url != config.url),
            ("command", self.command != config.command),
            (
                "args",
                self.args.as_deref().unwrap_or_default() != config.args,
            ),
            (
                "env",
                self.env
                    .as_ref()
                    .map_or_else(|| !config.env.is_empty(), |env| *env != config.env),
            ),
            (
                "headers",
                self.headers.as_ref().map_or_else(
                    || !config.headers.is_empty(),
                    |headers| *headers != config.headers,
                ),
            ),
            (
                "connect_timeout",
                self.connect_timeout != config.connect_timeout,
            ),
        ]
        .into_iter()
        .find_map(|(field, different)| different.then_some(field))
    }

    fn needs_update(&self, config: &Config) -> bool {
        self.runtime_diff(config).is_some()
            || self.runtime_hook != config.runtime_hook
            || self.args.is_none()
            || self.env.is_none()
            || self.headers.is_none()
    }
}

fn stored_json<T>(
    raw: Option<&str>,
    label: &str,
    parse: impl FnOnce(&Value, &str) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value: Value =
        serde_json::from_str(raw).map_err(|_| format!("Invalid stored MCP instance {label}"))?;
    if value.is_null() {
        return Ok(None);
    }
    parse(&value, label).map(Some)
}

pub(super) async fn adopt_legacy(
    pool: &Pool,
    report: &mut McpTemplateSyncReport,
) -> Result<(), String> {
    let rows = pool
        .transaction(None, async |transaction| {
            transaction
                .query(
                    "SELECT s.id::text, t.id::text, s.name
                 FROM mcp_servers s JOIN mcp_server_templates t USING (name, project_id)
                 WHERE s.project_id = $1::text::uuid AND t.owner = $2 AND s.template_id IS NULL
                 ORDER BY s.name",
                    &[&GLOBAL_PROJECT_ID, &BUNDLED_TAG],
                )
                .await
        })
        .await
        .map_err(pool_database_error)?;
    for row in rows {
        let id: &str = row.get(0);
        let template_id: &str = row.get(1);
        let name: &str = row.get(2);
        let result = pool
            .transaction_with_savepoints(None, async |transaction| {
                transaction
                    .with_savepoint(async |entry| adopt_one(entry, id, template_id, name).await)
                    .await
            })
            .await
            .map_err(pool_database_error)?;
        match result {
            Ok(Some(reason)) => {
                report
                    .adoption_skipped
                    .insert(name.to_owned(), reason.to_owned());
            }
            Ok(None) => {}
            Err(error) => report
                .errors
                .push(format!("Failed to adopt MCP instance '{name}': {error}")),
        }
    }
    Ok(())
}

async fn adopt_one(
    transaction: &Savepoint<'_>,
    id: &str,
    template_id: &str,
    name: &str,
) -> Result<Option<&'static str>, String> {
    let Some(template) = locked_template(transaction, template_id, true).await? else {
        return Ok(None);
    };
    let Some(instance) = locked_instance(transaction, id, None, GLOBAL_PROJECT_ID, name).await?
    else {
        return Ok(None);
    };
    let values = instance.inverted_values(&template);
    if let Some(reason) = template
        .params
        .iter()
        .find_map(|param| param.default_reference_mismatch(&values))
    {
        return Ok(Some(reason));
    }
    let references =
        existing_references(transaction, &template, &values, GLOBAL_PROJECT_ID).await?;
    let Ok((config, resolved)) = template.expand(&values, &references) else {
        return Ok(Some("expand"));
    };
    if let Some(field) = instance.runtime_diff(&config) {
        return Ok(Some(field));
    }
    let values =
        serde_json::to_string(&resolved).map_err(|_| "Cannot encode MCP template values")?;
    transaction.execute(
        "UPDATE mcp_servers SET template_id = $2::text::uuid, template_values = $3::text::jsonb, updated_at = now()
         WHERE id = $1::text::uuid", &[&id, &template_id, &values],
    ).await.map_err(pool_database_error)?;
    Ok(None)
}

pub(super) async fn refresh(pool: &Pool) -> McpTemplateRefreshReport {
    let mut report = McpTemplateRefreshReport::default();
    if let Err(error) = refresh_all(pool, &mut report).await {
        report.scan_error = Some(error);
    }
    report
}

async fn refresh_all(pool: &Pool, report: &mut McpTemplateRefreshReport) -> Result<(), String> {
    let mut client = pool.get().await.map_err(|error| error.to_string())?;
    let rows = client
        .query(
            "SELECT id::text, template_id::text, project_id::text, name
         FROM mcp_servers WHERE template_id IS NOT NULL ORDER BY id",
            &[],
        )
        .await
        .map_err(db_error)?;
    for row in rows {
        let id: &str = row.get(0);
        let template_id: &str = row.get(1);
        let project_id: &str = row.get(2);
        let name: &str = row.get(3);
        let transaction = client.transaction().await.map_err(db_error)?;
        let result = refresh_one(&transaction, id, template_id, project_id, name).await;
        let result = match result {
            Ok(refreshed) => transaction
                .commit()
                .await
                .map(|()| refreshed)
                .map_err(db_error),
            Err(error) => {
                transaction.rollback().await.map_err(db_error)?;
                Err(error)
            }
        };
        match result {
            Ok(refreshed) => report.refreshed += usize::from(refreshed),
            Err(error) => {
                report.errors.insert(
                    id.to_owned(),
                    McpTemplateRefreshError {
                        name: name.to_owned(),
                        project_id: project_id.to_owned(),
                        error,
                    },
                );
            }
        }
    }
    Ok(())
}

async fn refresh_one(
    transaction: &Transaction<'_>,
    id: &str,
    template_id: &str,
    scope: &str,
    name: &str,
) -> Result<bool, String> {
    let Some(template) = locked_template(transaction, template_id, false).await? else {
        return Ok(false);
    };
    let Some(instance) = locked_instance(transaction, id, Some(template_id), scope, name).await?
    else {
        return Ok(false);
    };
    let values = template_values(instance.values.as_deref())?;
    let references = existing_references(transaction, &template, &values, scope).await?;
    let (config, _) = template.expand(&values, &references)?;
    if !instance.needs_update(&config) {
        return Ok(true);
    }

    reject_managed_secret_changes(transaction, id, scope, name, &instance, &config).await?;
    let args = (instance.args.as_ref() != Some(&config.args))
        .then(|| serde_json::json!(config.args).to_string());
    let env = (instance.env.as_ref() != Some(&config.env))
        .then(|| serde_json::json!(config.env).to_string());
    let headers = (instance.headers.as_ref() != Some(&config.headers))
        .then(|| serde_json::json!(config.headers).to_string());
    transaction.execute(
        "UPDATE mcp_servers SET transport = $2, url = $3, command = $4,
             args = COALESCE($5::text::jsonb, args), env = COALESCE($6::text::jsonb, env),
             headers = COALESCE($7::text::jsonb, headers),
             connect_timeout = CASE WHEN COALESCE(connect_timeout, 30.0) = $8 THEN connect_timeout ELSE $8 END,
             runtime_hook = $9, updated_at = now()
         WHERE id = $1::text::uuid",
        &[&id, &config.transport, &config.url, &config.command, &args, &env,
          &headers, &config.connect_timeout, &config.runtime_hook],
    ).await.map_err(db_error)?;
    Ok(true)
}

trait InstanceReads: Sync {
    fn read_one(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> impl Future<Output = Result<Option<Row>, String>> + Send;

    fn read_rows(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> impl Future<Output = Result<Vec<Row>, String>> + Send;
}

impl InstanceReads for Transaction<'_> {
    async fn read_one(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, String> {
        self.query_opt(sql, params).await.map_err(db_error)
    }

    async fn read_rows(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, String> {
        self.query(sql, params).await.map_err(db_error)
    }
}

impl InstanceReads for Savepoint<'_> {
    async fn read_one(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, String> {
        self.query_opt(sql, params)
            .await
            .map_err(pool_database_error)
    }

    async fn read_rows(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, String> {
        self.query(sql, params).await.map_err(pool_database_error)
    }
}

async fn locked_template(
    transaction: &impl InstanceReads,
    id: &str,
    bundled_only: bool,
) -> Result<Option<Template>, String> {
    let row = transaction
        .read_one(
            "SELECT definition::text FROM mcp_server_templates
         WHERE id = $1::text::uuid AND (NOT $2 OR (owner = $3 AND project_id = $4::text::uuid))
         FOR SHARE",
            &[&id, &bundled_only, &BUNDLED_TAG, &GLOBAL_PROJECT_ID],
        )
        .await?;
    row.map(|row| {
        let definition = serde_json::from_str(row.get::<_, &str>(0))
            .map_err(|_| "Invalid stored MCP template definition")?;
        Template::parse(&definition)
    })
    .transpose()
}

async fn locked_instance(
    transaction: &impl InstanceReads,
    id: &str,
    template_id: Option<&str>,
    scope: &str,
    name: &str,
) -> Result<Option<Instance>, String> {
    let row = transaction
        .read_one(
            "SELECT transport, url, command, args::text, env::text, headers::text,
                connect_timeout, runtime_hook, template_values::text FROM mcp_servers
         WHERE id = $1::text::uuid AND template_id IS NOT DISTINCT FROM $2::text::uuid
           AND project_id = $3::text::uuid AND name = $4
         FOR UPDATE",
            &[&id, &template_id, &scope, &name],
        )
        .await?;
    row.map(Instance::read).transpose()
}

async fn existing_references(
    transaction: &impl InstanceReads,
    template: &Template,
    values: &TextMap,
    scope: &str,
) -> Result<HashSet<String>, String> {
    let names: Vec<_> = template.reference_names(values).into_iter().collect();
    if names.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = transaction
        .read_rows(
            "SELECT DISTINCT name FROM secrets WHERE name = ANY($1::text[])
         AND project_id IN ($2::text::uuid, $3::text::uuid)",
            &[&names, &scope, &GLOBAL_PROJECT_ID],
        )
        .await?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

async fn reject_managed_secret_changes(
    transaction: &Transaction<'_>,
    id: &str,
    scope: &str,
    name: &str,
    instance: &Instance,
    config: &Config,
) -> Result<(), String> {
    let mappings = [
        ("env", instance.env.as_ref(), &config.env),
        ("headers", instance.headers.as_ref(), &config.headers),
    ];
    for (field, old, new) in mappings {
        if old != Some(new)
            && new
                .iter()
                .any(|(key, value)| credential_literal(key, value))
        {
            return Err(format!(
                "MCP template refresh requires managed secret persistence for {field}"
            ));
        }
    }
    for (field, old, _) in mappings {
        for (key, value) in old.into_iter().flatten() {
            let Some(reference) = value.strip_prefix(SECRET_REF_PREFIX) else {
                continue;
            };
            let (slot, description) = managed_slot(scope, name, field, key);
            if reference != slot
                || [&config.env, &config.headers]
                    .iter()
                    .flat_map(|mapping| mapping.values())
                    .any(|value| {
                        references(value).any(|reference| reference.eq_ignore_ascii_case(&slot))
                    })
            {
                continue;
            }
            if unused_managed_slot(transaction, id, scope, &slot, &description).await? {
                return Err("MCP template refresh requires managed secret cleanup".to_owned());
            }
        }
    }
    Ok(())
}

fn credential_literal(key: &str, value: &str) -> bool {
    if references(value).next().is_some() {
        return false;
    }
    let normalized = key.to_lowercase();
    let mut previous = "";
    for token in normalized
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
    {
        if matches!(
            token,
            "auth"
                | "authorization"
                | "credential"
                | "credentials"
                | "cookie"
                | "passwd"
                | "password"
                | "secret"
                | "token"
                | "apikey"
        ) || (token == "key" && matches!(previous, "api" | "client" | "private" | "signing"))
        {
            return true;
        }
        previous = token;
    }
    static VALUE_FORM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r"(?i)\A(?:(?:bearer|basic)\s+\S+|sk-(?:proj-)?[A-Za-z0-9_-]{12,}",
        r"|gh[pousr]_[A-Za-z0-9_]{12,}|github_pat_[A-Za-z0-9_]{12,}|xox[baprs]-[A-Za-z0-9-]{12,})\z",
    )).expect("constant credential form pattern")
    });
    VALUE_FORM.is_match(strip(value)).unwrap_or(true)
}

fn references(value: &str) -> impl Iterator<Item = &str> {
    value
        .match_indices(SECRET_REF_PREFIX)
        .filter_map(|(index, prefix)| {
            let suffix = &value[index + prefix.len()..];
            let first = *suffix.as_bytes().first()?;
            if !first.is_ascii_alphabetic() && first != b'_' {
                return None;
            }
            let end = suffix
                .bytes()
                .position(|byte| !byte.is_ascii_alphanumeric() && byte != b'_')
                .unwrap_or(suffix.len());
            Some(&suffix[..end])
        })
}

fn managed_slot(scope: &str, server: &str, field: &str, key: &str) -> (String, String) {
    let server = server.to_lowercase();
    let key = key.to_lowercase();
    let identity = ["database", scope, &server, field, &key].join("\0");
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(identity.as_bytes()) {
        write!(digest, "{byte:02x}").expect("write to String");
    }
    let server = slot_component(&server, "server");
    let key = slot_component(&key, "value");
    (
        format!("mcp_{server}_{field}_{key}_{}", &digest[..16]),
        format!("Gobby-managed MCP secret:{digest}"),
    )
}

fn slot_component(value: &str, fallback: &str) -> String {
    let normalized = value
        .split(|ch: char| !(ch.is_ascii_lowercase() || ch.is_ascii_digit()))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if normalized.is_empty() {
        return fallback.to_owned();
    }
    normalized.chars().take(24).collect()
}

async fn unused_managed_slot(
    transaction: &Transaction<'_>,
    id: &str,
    scope: &str,
    slot: &str,
    description: &str,
) -> Result<bool, String> {
    // Examine only the exact slot's ownership metadata and boolean reference use.
    // Never select another row's contents or the managed secret payload.
    let row = transaction.query_one(
        r#"SELECT EXISTS (
               SELECT 1 FROM secrets WHERE name = $3 AND project_id = $2::text::uuid AND description = $4
           ) AND NOT EXISTS (
               SELECT 1 FROM config_store c,
                   LATERAL regexp_matches(c.value, '[$]secret:([A-Za-z_][A-Za-z0-9_]*)', 'g') AS ref(parts)
               WHERE lower(ref.parts[1] COLLATE "C") = $3
           ) AND NOT EXISTS (
               SELECT 1 FROM mcp_servers s,
                   LATERAL jsonb_path_query(jsonb_build_array(s.env, s.headers),
                       'strict $.** ? (@.type() == "string")') AS item(value),
                   LATERAL regexp_matches(item.value #>> '{}', '[$]secret:([A-Za-z_][A-Za-z0-9_]*)', 'g') AS ref(parts)
               WHERE s.id <> $1::text::uuid AND lower(ref.parts[1] COLLATE "C") = $3
           )"#,
        &[&id, &scope, &slot, &description],
    ).await.map_err(db_error)?;
    Ok(row.get(0))
}

fn template_values(raw: Option<&str>) -> Result<TextMap, String> {
    let Some(raw) = raw else {
        return Ok(TextMap::new());
    };
    // Enforce the same JSON parsing bounds as the stored maps. Use raw number
    // tokens for materialization because Python retains arbitrary-size integers.
    let error = |_| "Invalid stored MCP instance template_values".to_owned();
    serde_json::from_str::<Value>(raw).map_err(error)?;
    let fields: Option<BTreeMap<String, &RawValue>> = serde_json::from_str(raw).map_err(error)?;
    fields
        .unwrap_or_default()
        .into_iter()
        .map(|(key, value)| {
            value_as_python_text(value, false)
                .map(|value| (key, value))
                .map_err(error)
        })
        .collect()
}

fn value_as_python_text(value: &RawValue, nested: bool) -> Result<String, serde_json::Error> {
    let raw = value.get();
    match raw.as_bytes().first() {
        Some(b'"') => {
            let text: String = serde_json::from_str(raw)?;
            Ok(if nested { repr(&text) } else { text })
        }
        Some(b'n') => Ok("None".to_owned()),
        Some(b't') => Ok("True".to_owned()),
        Some(b'f') => Ok("False".to_owned()),
        Some(b'[') => {
            let values: Vec<&RawValue> = serde_json::from_str(raw)?;
            let items = values
                .into_iter()
                .map(|value| value_as_python_text(value, true))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("[{}]", items.join(", ")))
        }
        Some(b'{') => {
            // The Python hub loader reserializes JSONB containers with sorted keys.
            let values: BTreeMap<String, &RawValue> = serde_json::from_str(raw)?;
            let items = values
                .into_iter()
                .map(|(key, value)| {
                    Ok(format!(
                        "{}: {}",
                        repr(&key),
                        value_as_python_text(value, true)?
                    ))
                })
                .collect::<Result<Vec<_>, serde_json::Error>>()?;
            Ok(format!("{{{}}}", items.join(", ")))
        }
        _ => canonical_rule_json(raw),
    }
}
