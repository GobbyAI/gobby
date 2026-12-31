use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::sync::LazyLock;

use fancy_regex::Regex;
use gobby_core::postgres_pool::{FenceCapture, Pool, Savepoint, Transaction, TransactionError};
use gobby_runtime::reserved_names::mcp_refusal;
use gobby_runtime::secret_write::{self, SecretWriteError};
use gobby_runtime::secrets::SecretStore;
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::agent_model::python::{repr, strip};
use crate::rule_digest::canonical_rule_json;
use crate::sync::revisions::pool_database_error;

use super::model::{Config, SECRET_REF_PREFIX, Template, TextMap, string_map, strings};
use super::{
    BUNDLED_TAG, GLOBAL_PROJECT_ID, McpTemplateExpansion, McpTemplateRefreshError,
    McpTemplateRefreshReport, McpTemplateSyncReport, db_error,
};

pub(super) async fn expand_installed(
    transaction: &Transaction<'_>,
    template_id: Uuid,
    project_id: Uuid,
    values: &TextMap,
) -> Result<McpTemplateExpansion, String> {
    let row = transaction
        .query_opt(
            "SELECT definition::text FROM mcp_server_templates
             WHERE id = $1 AND project_id IN ($2, $3::text::uuid) AND enabled FOR SHARE",
            &[&template_id, &project_id, &GLOBAL_PROJECT_ID],
        )
        .await
        .map_err(redacted)?
        .ok_or("MCP template is unavailable in the instance scope")?;
    let definition = serde_json::from_str(row.get::<_, &str>(0))
        .map_err(|_| "Invalid stored MCP template definition")?;
    let template = Template::parse(&definition)?;
    let references =
        existing_references(transaction, &template, values, &project_id.to_string()).await?;
    let (config, values, missing_secrets) = template.expand(values, &references)?;
    Ok(McpTemplateExpansion {
        config,
        description: template.description,
        values,
        missing_secrets,
    })
}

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
    let Some(template) = locked_template(transaction, template_id, true, None).await? else {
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
    let Ok((config, resolved, _)) = template.expand(&values, &references) else {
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RefreshMode {
    TemplateSync,
    NativeRegistry,
}

pub(super) async fn refresh(
    pool: &Pool,
    store: &SecretStore,
    mode: RefreshMode,
) -> McpTemplateRefreshReport {
    let mut report = McpTemplateRefreshReport::default();
    // Every instance write runs under the authority the refresh entered with, so a lease lost
    // part way refuses the remaining writes instead of rebinding them.
    let capture = FenceCapture::current().unwrap_or_else(|| pool.capture_fence());
    if let Err(error) = capture
        .scope(refresh_all(pool, store, mode, &mut report))
        .await
    {
        report.scan_error = Some(error);
    }
    report
}

/// One instance's failure: its own refusal, or the transaction's.
enum RefreshFailure {
    Instance(String),
    /// The managed slot the instance's `field` needs holds a row another owner marked, which
    /// refresh leaves untouched.
    UnownedSecretSlot {
        field: &'static str,
    },
    Transaction(TransactionError),
}

/// A refresh-path failure with only its SQLSTATE: a server message can quote the values
/// being written.
fn redacted(error: TransactionError) -> String {
    match error {
        TransactionError::Server(error) => db_error(error),
        error => error.to_string(),
    }
}

impl From<TransactionError> for RefreshFailure {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

impl From<String> for RefreshFailure {
    fn from(error: String) -> Self {
        Self::Instance(error)
    }
}

async fn refresh_all(
    pool: &Pool,
    store: &SecretStore,
    mode: RefreshMode,
    report: &mut McpTemplateRefreshReport,
) -> Result<(), String> {
    let rows = pool
        .transaction(None, async |transaction| {
            transaction
                .query(
                    "SELECT id::text, template_id::text, project_id::text, name
                 FROM mcp_servers WHERE template_id IS NOT NULL ORDER BY id",
                    &[],
                )
                .await
        })
        .await
        .map_err(redacted)?;
    for row in rows {
        let id: &str = row.get(0);
        let template_id: &str = row.get(1);
        let project_id: &str = row.get(2);
        let name: &str = row.get(3);
        let result = pool
            .transaction(None, async |transaction| {
                refresh_one(transaction, store, id, template_id, project_id, name, mode).await
            })
            .await;
        let error = match result {
            Ok(refreshed) => {
                report.refreshed += usize::from(refreshed);
                continue;
            }
            // A stale authority refuses every later write too: stop before attempting one.
            Err(RefreshFailure::Transaction(error @ TransactionError::Stale(_))) => {
                return Err(error.to_string());
            }
            Err(RefreshFailure::Transaction(error)) => redacted(error),
            Err(RefreshFailure::Instance(error)) => error,
            Err(RefreshFailure::UnownedSecretSlot { field }) => {
                format!(
                    "MCP template refresh found another owner's managed secret slot for {field}"
                )
            }
        };
        report.errors.insert(
            id.to_owned(),
            McpTemplateRefreshError {
                name: name.to_owned(),
                project_id: project_id.to_owned(),
                error,
            },
        );
    }
    Ok(())
}

async fn refresh_one(
    transaction: &Transaction<'_>,
    store: &SecretStore,
    id: &str,
    template_id: &str,
    scope: &str,
    name: &str,
    mode: RefreshMode,
) -> Result<bool, RefreshFailure> {
    let native_scope = (mode == RefreshMode::NativeRegistry).then_some(scope);
    let Some(template) = locked_template(transaction, template_id, false, native_scope).await?
    else {
        if native_scope.is_some() {
            return Err("MCP template is unavailable in the instance scope"
                .to_owned()
                .into());
        }
        return Ok(false);
    };
    let Some(instance) = locked_instance(transaction, id, Some(template_id), scope, name).await?
    else {
        return Ok(false);
    };
    let values = template_values(instance.values.as_deref())?;
    let references = existing_references(transaction, &template, &values, scope).await?;
    let (config, _, _) = template.expand(&values, &references)?;
    if mode == RefreshMode::NativeRegistry && config.transport == "websocket" {
        return Err(
            "WebSocket MCP servers are unavailable in the native registry"
                .to_owned()
                .into(),
        );
    }
    if !instance.needs_update(&config) {
        return Ok(true);
    }
    let named = config
        .env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()));
    if let Some(refusal) = mcp_refusal(config.args.iter().map(String::as_str), named) {
        return Err(refusal.into());
    }

    let env = protected(
        transaction,
        store,
        scope,
        name,
        "env",
        instance.env.as_ref(),
        &config.env,
    )
    .await?;
    let headers = protected(
        transaction,
        store,
        scope,
        name,
        "headers",
        instance.headers.as_ref(),
        &config.headers,
    )
    .await?;
    let json = |mapping: &TextMap| serde_json::json!(mapping).to_string();
    let args = (instance.args.as_ref() != Some(&config.args))
        .then(|| serde_json::json!(config.args).to_string());
    let (new_env, new_headers) = (env.as_ref().map(json), headers.as_ref().map(json));
    transaction.execute(
        "UPDATE mcp_servers SET transport = $2, url = $3, command = $4,
             args = COALESCE($5::text::jsonb, args), env = COALESCE($6::text::jsonb, env),
             headers = COALESCE($7::text::jsonb, headers),
             connect_timeout = CASE WHEN COALESCE(connect_timeout, 30.0) = $8 THEN connect_timeout ELSE $8 END,
             runtime_hook = $9, updated_at = now()
         WHERE id = $1::text::uuid",
        &[&id, &config.transport, &config.url, &config.command, &args, &new_env,
          &new_headers, &config.connect_timeout, &config.runtime_hook],
    ).await.map_err(redacted)?;
    release_replaced_slots(transaction, scope, name, &instance).await?;
    Ok(true)
}

/// The store's scope for an instance's project: `None` for the global one.
fn store_scope(scope: &str) -> Result<Option<Uuid>, String> {
    if scope == GLOBAL_PROJECT_ID {
        return Ok(None);
    }
    Uuid::parse_str(scope)
        .map(Some)
        .map_err(|_| "Invalid MCP instance project scope".to_owned())
}

/// A store failure with no stored or written value.
fn secret_failure(error: SecretWriteError) -> String {
    match error {
        SecretWriteError::Database(error) => redacted(error),
        error => error.to_string(),
    }
}

/// `protect_mcp_mapping` for a changed template-owned mapping: each credential literal moves to
/// its managed slot and the mapping holds the slot's reference. `None` keeps the stored mapping.
async fn protected(
    transaction: &Transaction<'_>,
    store: &SecretStore,
    scope: &str,
    server: &str,
    field: &'static str,
    stored: Option<&TextMap>,
    expanded: &TextMap,
) -> Result<Option<TextMap>, RefreshFailure> {
    if stored == Some(expanded) {
        return Ok(None);
    }
    let mut protected = TextMap::new();
    for (key, value) in expanded {
        if !credential_literal(key, value) {
            protected.insert(key.clone(), value.clone());
            continue;
        }
        let (slot, description) = managed_slot(scope, server, field, key);
        let written = secret_write::set_owned_scoped(
            transaction,
            store,
            &slot,
            value,
            "mcp_server",
            &description,
            store_scope(scope)?,
        )
        .await
        .map_err(secret_failure)?;
        if !written {
            return Err(RefreshFailure::UnownedSecretSlot { field });
        }
        protected.insert(key.clone(), format!("{SECRET_REF_PREFIX}{slot}"));
    }
    Ok(Some(protected))
}

/// Whether any config value or MCP env or header string, this instance's rewritten row included,
/// references `slot`. The database answers with one boolean; no referencing value leaves it.
async fn slot_referenced(transaction: &Transaction<'_>, slot: &str) -> Result<bool, String> {
    let row = transaction
        .query_one(
            r#"SELECT EXISTS (
                   SELECT 1 FROM config_store c,
                       LATERAL regexp_matches(c.value, '[$]secret:([A-Za-z_][A-Za-z0-9_]*)', 'g') AS ref(parts)
                   WHERE lower(ref.parts[1] COLLATE "C") = $1
               ) OR EXISTS (
                   SELECT 1 FROM mcp_servers s,
                       LATERAL jsonb_path_query(jsonb_build_array(s.env, s.headers),
                           'strict $.** ? (@.type() == "string")') AS item(value),
                       LATERAL regexp_matches(item.value #>> '{}', '[$]secret:([A-Za-z_][A-Za-z0-9_]*)', 'g') AS ref(parts)
                   WHERE lower(ref.parts[1] COLLATE "C") = $1
               )"#,
            &[&slot],
        )
        .await
        .map_err(redacted)?;
    Ok(row.get(0))
}

/// `cleanup_replaced_mcp_secrets` after the instance row is written: delete each managed slot the
/// stored mappings owned that no persisted row references any more.
async fn release_replaced_slots(
    transaction: &Transaction<'_>,
    scope: &str,
    server: &str,
    instance: &Instance,
) -> Result<(), RefreshFailure> {
    for (field, stored) in [("env", &instance.env), ("headers", &instance.headers)] {
        for (key, value) in stored.iter().flatten() {
            let (slot, description) = managed_slot(scope, server, field, key);
            if value.strip_prefix(SECRET_REF_PREFIX) != Some(slot.as_str()) {
                continue;
            }
            // Lock the exact same-scope slot only while it carries this instance's ownership
            // marker, so the marker holds through the deletion. Select no secret payload.
            let owned = transaction
                .query_opt(
                    "SELECT 1 FROM secrets
                     WHERE name = $1 AND project_id = $2::text::uuid AND description = $3
                     FOR UPDATE",
                    &[&slot, &scope, &description],
                )
                .await
                .map_err(redacted)?
                .is_some();
            if !owned || slot_referenced(transaction, &slot).await? {
                continue;
            }
            // The lock keeps the marker, so the owned delete removes the row; a false would
            // mean an absent or re-owned row, which stays as it is.
            let _released = secret_write::delete_owned_scoped(
                transaction,
                &slot,
                &description,
                store_scope(scope)?,
            )
            .await
            .map_err(secret_failure)?;
        }
    }
    Ok(())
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
        self.query_opt(sql, params).await.map_err(redacted)
    }

    async fn read_rows(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, String> {
        self.query(sql, params).await.map_err(redacted)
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
    scope: Option<&str>,
) -> Result<Option<Template>, String> {
    let row = transaction
        .read_one(
            "SELECT definition::text FROM mcp_server_templates
         WHERE id = $1::text::uuid AND (NOT $2 OR (owner = $3 AND project_id = $4::text::uuid))
           AND ($5::text IS NULL OR project_id IN ($5::text::uuid, $4::text::uuid))
         FOR SHARE",
            &[&id, &bundled_only, &BUNDLED_TAG, &GLOBAL_PROJECT_ID, &scope],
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

fn credential_literal(key: &str, value: &str) -> bool {
    references(value).next().is_none() && credential_shaped(key, value)
}

/// Accept only complete secret references in credential-shaped copy fields.
pub fn has_unprotected_credential(key: &str, value: &str) -> bool {
    let value = strip(value);
    let mut parts = value.split_whitespace();
    let first = parts.next().unwrap_or_default();
    let auth_scheme = first.eq_ignore_ascii_case("bearer") || first.eq_ignore_ascii_case("basic");
    let reference = match parts.next() {
        None => first,
        Some(second) if auth_scheme && parts.next().is_none() => second,
        _ => "",
    };
    let protected = reference
        .strip_prefix(SECRET_REF_PREFIX)
        .is_some_and(|name| references(reference).next() == Some(name));
    !protected && (auth_scheme || credential_shaped(key, value))
}

fn credential_shaped(key: &str, value: &str) -> bool {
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
        // Python's `\s` is Unicode White_Space plus the separators U+001C..U+001F.
        Regex::new(concat!(
        r"(?i)\A(?:(?:bearer|basic)[\s\x1c-\x1f]+[^\s\x1c-\x1f]+|sk-(?:proj-)?[A-Za-z0-9_-]{12,}",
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
