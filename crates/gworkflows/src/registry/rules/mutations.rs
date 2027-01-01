//! HTTP rule updates, toggles, and deletes.

use axum::RequestPartsExt;
use axum::body::Body;
use axum::extract::Path;
use axum::http::{StatusCode as Status, request::Parts};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::workflow_export::ExportKind;
use gobby_templates::rule_normalization::prepare_rule_definition_for_persist;
use serde_json::{Map, Value, json};

use super::super::exports::Destination;
use super::super::rule_store::{self, RuleRow, RuleUpdate};
use super::super::{RuleServices, validation, views};
use super::{
    Query, Refused, Reply, Route, admit_regexes, detail, internal_error, json_body, success,
    unprocessable,
};
use crate::definitions::{EffectType, RuleDefinitionBody};

pub(super) async fn serve(
    services: &RuleServices,
    parts: &mut Parts,
    route: Route,
    body: Body,
) -> Reply {
    if !matches!(
        admission::of(parts),
        Admission::Admitted(Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. })
    ) {
        return Err(Box::new(
            Refusal::new(Status::UNAUTHORIZED, Some("route_not_permitted")).into_response(),
        ));
    }

    if matches!(route, Route::Delete) {
        let name = rule_name(parts).await?;
        let query = Query::of(parts);
        let force = query.flag("force")?.unwrap_or(false);
        let mutation = services.exports.begin(ExportKind::Rule, &name).await;
        let row = delete(
            services,
            &name,
            query.last("project_id"),
            force,
            WriteAuthority::HttpOperator,
        )
        .await
        .map_err(Failure::http)?;
        if row.tag_names().any(|tag| tag == "user")
            && let Some(destination) = Destination::global(services)
        {
            mutation.finish(destination, None).await;
        }
        return success(
            Status::OK,
            Map::from_iter([("deleted".into(), json!({"id": row.id, "name": row.name}))]),
        );
    }

    let body = json_body(&parts.headers, body).await?;
    let request = body.as_object().ok_or_else(|| invalid_type("body"))?;
    if matches!(route, Route::BulkToggle) {
        return bulk_toggle(services, request).await;
    }

    let name = rule_name(parts).await?;
    let query = Query::of(parts);
    let target = Target::Name(&name, query.last("project_id"));
    let toggle = matches!(route, Route::Toggle);
    let fields = if toggle {
        toggle_fields(request)?
    } else {
        update_fields(&name, request)?
    };
    let (row, warnings) = write(services, target, fields, WriteAuthority::HttpOperator)
        .await
        .map_err(|failure| failure.http())?;
    let body = row.body().unwrap_or_default();
    let mut rule = views::detail(&row, &body, warnings);
    if !toggle && let Some(fields) = rule.as_object_mut() {
        for name in ["audience", "agent_scope", "project_id"] {
            fields.remove(name);
        }
    }
    success(Status::OK, Map::from_iter([("rule".into(), rule)]))
}

async fn rule_name(parts: &mut Parts) -> Result<String, Refused> {
    match parts.uri.path() {
        "/api/rules/groups" => Ok("groups".into()),
        "/api/rules/tags" => Ok("tags".into()),
        _ => parts
            .extract::<Path<String>>()
            .await
            .map(|Path(name)| name)
            .map_err(|_| detail(Status::BAD_REQUEST, "Invalid rule name")),
    }
}

fn invalid_type(key: &str) -> Refused {
    unprocessable(&["body", key], "type_error", "Input has an invalid type")
}

fn required<'a>(request: &'a Map<String, Value>, key: &str) -> Result<&'a Value, Refused> {
    request
        .get(key)
        .ok_or_else(|| unprocessable(&["body", key], "missing", "Field required"))
}

fn toggle_fields(request: &Map<String, Value>) -> Result<RuleUpdate, Refused> {
    let enabled = required(request, "enabled")?
        .as_bool()
        .ok_or_else(|| invalid_type("enabled"))?;
    Ok(RuleUpdate {
        enabled: Some(enabled),
        ..RuleUpdate::default()
    })
}

pub(in crate::registry) fn update_fields(
    name: &str,
    request: &Map<String, Value>,
) -> Result<RuleUpdate, Refused> {
    let mut fields = RuleUpdate::default();
    let mut metadata = Map::new();
    if let Some(definition) = request.get("definition").filter(|value| !value.is_null()) {
        let mut body = definition
            .as_object()
            .cloned()
            .ok_or_else(|| invalid_type("definition"))?;
        body.remove("name");
        for key in ["description", "enabled", "priority", "tags"] {
            if let Some(value) = body.remove(key) {
                metadata.insert(key.to_owned(), value);
            }
        }
        fields.definition = Some(
            prepare_rule_definition_for_persist(name, body)
                .map_err(|error| detail(Status::BAD_REQUEST, error))?,
        );
    }
    let optional = |key| request.get(key).or_else(|| metadata.get(key));
    let text = |key| {
        optional(key)
            .filter(|value| !value.is_null())
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid_type(key))
            })
            .transpose()
    };
    fields.name = text("name")?;
    if optional("description").is_some() {
        fields.description = Some(text("description")?);
    }
    if let Some(value) = optional("enabled").filter(|value| !value.is_null()) {
        fields.enabled = Some(value.as_bool().ok_or_else(|| invalid_type("enabled"))?);
    }
    if let Some(value) = optional("priority").filter(|value| !value.is_null()) {
        fields.priority = Some(
            value
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| invalid_type("priority"))?,
        );
    }
    if let Some(tags) = optional("tags") {
        if !tags.is_null()
            && !tags
                .as_array()
                .is_some_and(|tags| tags.iter().all(Value::is_string))
        {
            return Err(invalid_type("tags"));
        }
        fields.tags = Some(tags.clone());
    }
    if fields.is_empty() {
        return Err(detail(Status::BAD_REQUEST, "No fields to update"));
    }
    Ok(fields)
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Name(&'a str, Option<&'a str>),
    SourceRow(&'a RuleRow),
}

impl Target<'_> {
    fn name(&self) -> &str {
        match self {
            Self::Name(name, _) => name,
            Self::SourceRow(row) => &row.name,
        }
    }
}

pub(in crate::registry) enum Failure {
    Missing(String),
    Conflict(String),
    Invalid(String),
    Bundled(String),
    Reserved(String),
    Store,
}

impl From<TransactionError> for Failure {
    fn from(_: TransactionError) -> Self {
        Self::Store
    }
}

impl From<rule_store::ReadError> for Failure {
    fn from(_: rule_store::ReadError) -> Self {
        Self::Store
    }
}

impl From<validation::CapFailure> for Failure {
    fn from(error: validation::CapFailure) -> Self {
        match error {
            validation::CapFailure::Refused(message) => Self::Invalid(message),
            validation::CapFailure::Store(error) => error.into(),
        }
    }
}

impl Failure {
    fn http(self) -> Refused {
        match self {
            Self::Missing(name) => detail(Status::NOT_FOUND, format!("Rule '{name}' not found")),
            Self::Conflict(name) => {
                detail(Status::CONFLICT, format!("Rule '{name}' already exists"))
            }
            Self::Invalid(message) => detail(Status::BAD_REQUEST, message),
            Self::Bundled(message) | Self::Reserved(message) => detail(Status::FORBIDDEN, message),
            Self::Store => internal_error(),
        }
    }

    pub(in crate::registry) fn message(self) -> String {
        match self {
            Self::Missing(name) => format!("Rule '{name}' not found"),
            Self::Conflict(name) => format!("Rule '{name}' already exists"),
            Self::Invalid(message) | Self::Bundled(message) | Self::Reserved(message) => message,
            Self::Store => "operation failed".into(),
        }
    }
}

pub(in crate::registry) async fn delete(
    services: &RuleServices,
    name: &str,
    project: Option<&str>,
    force: bool,
    authority: WriteAuthority,
) -> Result<RuleRow, Failure> {
    services
        .pool()
        .transaction(None, async |txn| {
            let row = rule_store::lock_name(txn, name, project)
                .await?
                .ok_or_else(|| Failure::Missing(name.to_owned()))?;
            if matches!(authority, WriteAuthority::Mcp)
                && let Ok(body) = row.stored_object()
                && let Some(variable) = validation::reserved_writer(&body)
            {
                return Err(Failure::Reserved(format!(
                    "Rule effects cannot write reserved workflow variable '{variable}'"
                )));
            }
            if !force && row.tag_names().any(|tag| tag == "gobby") {
                return Err(Failure::Bundled(format!(
                    "Rule '{name}' is bundled and will be re-created on restart. \
                     Use force=True to delete anyway."
                )));
            }
            rule_store::tombstone_locked(txn, &row.id).await?;
            Ok(row)
        })
        .await
}

pub(in crate::registry) enum WriteAuthority {
    HttpOperator,
    Mcp,
}

pub(in crate::registry) async fn update_from_tool(
    services: &RuleServices,
    name: &str,
    project: Option<&str>,
    fields: RuleUpdate,
) -> Result<(RuleRow, Vec<Value>), Failure> {
    write(
        services,
        Target::Name(name, project),
        fields,
        WriteAuthority::Mcp,
    )
    .await
}

pub(in crate::registry) async fn toggle_from_tool(
    services: &RuleServices,
    name: &str,
    project: Option<&str>,
    enabled: bool,
) -> Result<(RuleRow, Vec<Value>), Failure> {
    write(
        services,
        Target::Name(name, project),
        RuleUpdate {
            enabled: Some(enabled),
            ..RuleUpdate::default()
        },
        WriteAuthority::Mcp,
    )
    .await
}

async fn write(
    services: &RuleServices,
    target: Target<'_>,
    mut fields: RuleUpdate,
    authority: WriteAuthority,
) -> Result<(RuleRow, Vec<Value>), Failure> {
    services
        .pool()
        .transaction(None, async |txn| {
            let row = match target {
                Target::Name(name, project) => rule_store::lock_name(txn, name, project).await?,
                Target::SourceRow(row) => {
                    rule_store::lock_source_row(txn, &row.id, &row.source).await?
                }
            }
            .ok_or_else(|| Failure::Missing(target.name().to_owned()))?;
            if matches!(authority, WriteAuthority::Mcp)
                && let Some(variable) = fields
                    .definition
                    .as_ref()
                    .and_then(validation::reserved_writer)
                    .or_else(|| {
                        row.stored_object()
                            .ok()
                            .as_ref()
                            .and_then(validation::reserved_writer)
                    })
            {
                return Err(Failure::Reserved(format!(
                    "Rule effects cannot write reserved workflow variable '{variable}'"
                )));
            }
            let bundled = row.tag_names().any(|tag| tag == "gobby");
            let name = fields.name.as_deref().unwrap_or(&row.name);
            if name != row.name {
                if bundled {
                    return Err(Failure::Invalid(
                        "Bundled template rules cannot be renamed".into(),
                    ));
                }
                if rule_store::name_taken(txn, name, &row.id).await? {
                    return Err(Failure::Conflict(name.to_owned()));
                }
            }
            if bundled && let Some(tags) = &mut fields.tags {
                if tags.is_null() {
                    *tags = json!(["gobby"]);
                } else if let Some(tags) = tags.as_array_mut()
                    && !tags.iter().any(|tag| tag == "gobby")
                {
                    tags.push(json!("gobby"));
                }
            }
            let warnings = check_edit(txn, &row, name, &fields).await?;
            let updated = rule_store::update_locked(txn, &row.id, &fields).await.map_err(|error| {
            if matches!(&error, rule_store::ReadError::Database(TransactionError::Server(error))
                if error.code().is_some_and(|code| code.code() == "23505"))
            {
                Failure::Conflict(name.to_owned())
            } else {
                error.into()
            }
        })?;
            Ok((updated, warnings))
        })
        .await
}

fn declares_global_proxy_hook(row: &RuleRow, handler: &str) -> bool {
    row.project_id.is_none()
        && row.body().is_ok_and(|body| {
            RuleDefinitionBody::parse(&Value::Object(body)).is_ok_and(|rule| {
                rule.effects.iter().any(|effect| {
                    effect.effect_type == EffectType::ProxyHook
                        && effect.handler.as_deref() == Some(handler)
                })
            })
        })
}

pub(in crate::registry) async fn global_proxy_hook_state(
    pool: &Pool,
    handler: &str,
) -> Result<Option<bool>, Failure> {
    pool.transaction(None, async |txn| {
        let rows = rule_store::list_live(txn, None, None, None).await?;
        let mut selected = rows
            .iter()
            .filter(|row| declares_global_proxy_hook(row, handler));
        Ok(selected
            .next()
            .map(|first| first.enabled || selected.any(|row| row.enabled)))
    })
    .await
}

pub(in crate::registry) async fn set_global_proxy_hook_state(
    pool: &Pool,
    handler: &str,
    enabled: bool,
) -> Result<bool, Failure> {
    pool.transaction(None, async |txn| {
        let mut selected = rule_store::list_live(txn, None, None, None).await?;
        selected.retain(|row| declares_global_proxy_hook(row, handler));
        // Lock every row before updates acquire the shared rules revision row.
        selected.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        for candidate in &mut selected {
            let row = rule_store::lock_source_row(txn, &candidate.id, &candidate.source)
                .await?
                .ok_or_else(|| Failure::Missing(candidate.name.clone()))?;
            if !declares_global_proxy_hook(&row, handler) {
                return Err(Failure::Invalid(format!(
                    "Rule '{}' changed during proxy hook selection",
                    row.name
                )));
            }
            *candidate = row;
        }
        let fields = RuleUpdate {
            enabled: Some(enabled),
            ..RuleUpdate::default()
        };
        for row in &selected {
            if row.enabled != enabled {
                check_edit(txn, row, &row.name, &fields).await?;
                rule_store::update_locked(txn, &row.id, &fields).await?;
            }
        }
        Ok(!selected.is_empty())
    })
    .await
}

async fn check_edit(
    txn: &gobby_core::postgres_pool::Transaction<'_>,
    row: &RuleRow,
    name: &str,
    fields: &RuleUpdate,
) -> Result<Vec<Value>, Failure> {
    let body = match &fields.definition {
        Some(body) => Value::Object(body.clone()),
        None => row.body().map_or(Value::Null, Value::Object),
    };
    if fields.disable_only() {
        return Ok(validation::cheap_warnings(name, &body).await);
    }
    let parsed = RuleDefinitionBody::parse(&body);
    let parsed = parsed.map_err(|error| Failure::Invalid(format!("Validation failed: {error}")))?;
    if fields.definition.is_some() {
        validation::check_cap(txn, name, &body, Some(&row.id)).await?;
        admit_regexes(&body).map_err(Failure::Invalid)?;
        validation::check_attestation_applicability(&parsed).map_err(Failure::Invalid)?;
    }
    let report = validation::dry_run(name, &body).await;
    if !report.errors.is_empty() {
        return Err(Failure::Invalid(format!(
            "Rule '{name}': {}",
            report.errors.join("; ")
        )));
    }
    Ok(report.warnings)
}

async fn bulk_toggle(services: &RuleServices, request: &Map<String, Value>) -> Reply {
    let source = required(request, "source")?
        .as_str()
        .ok_or_else(|| invalid_type("source"))?;
    let fields = toggle_fields(request)?;
    if !matches!(source, "installed" | "project") {
        return Err(detail(
            Status::BAD_REQUEST,
            "source must be 'installed' or 'project'",
        ));
    }
    let rows = services
        .pool()
        .transaction(None, async |txn| {
            rule_store::list_live(txn, None, None, None).await
        })
        .await
        .map_err(|_| internal_error())?;
    let mut count = 0;
    let mut failures = Vec::new();
    for row in rows.iter().filter(|row| row.source == source) {
        let fields = RuleUpdate {
            enabled: fields.enabled,
            ..RuleUpdate::default()
        };
        match write(
            services,
            Target::SourceRow(row),
            fields,
            WriteAuthority::HttpOperator,
        )
        .await
        {
            Ok(_) => count += 1,
            Err(failure) => failures.push(json!({
                "rule_id": row.id,
                "rule_name": row.name,
                "source": row.source,
                "error": failure.message(),
            })),
        }
    }
    let partial = !failures.is_empty();
    success(
        Status::OK,
        Map::from_iter([
            ("count".into(), json!(count)),
            ("failures".into(), Value::Array(failures)),
            ("partial".into(), json!(partial)),
        ]),
    )
}
