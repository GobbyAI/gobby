//! Native prompt routes: `GET /api/config/prompts`, and `GET`, `PUT` and `DELETE` on
//! `/api/config/prompts/{*path}`. The answers are Python's
//! (`src/gobby/servers/routes/configuration_prompts.py` over
//! `src/gobby/storage/prompts.py`), with the queries ported as written, except that a
//! save takes a JSON body: omitted fields inherit from the existing override, else the
//! effective record, and content that opens with a frontmatter block is refused.
//!
//! The save body is bounded by axum's default extractor limit of 2 MiB: a larger body
//! answers 413, where Python has no bound.

use std::path::Path;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{Response, StatusCode, Uri};
use openssl::sha::Sha1;
use serde_json::{Map, Value, json};
use tokio_postgres::GenericClient;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::RuntimeState;
use crate::config::json_response;

const DETAIL_PREFIX: &str = "/api/config/prompts/";

const FRONTMATTER_REFUSAL: &str = "Prompt content must not start with frontmatter; send description, version and variables as JSON fields";

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// The daemon's project, resolved once from the process working directory as Python's
/// `get_project_context(Path.cwd())` does at daemon start.
///
/// The first ancestor holding `.gobby/project.json` decides. An unreadable file, a
/// non-object document or a falsy `id` means no project. A string `id` is the project;
/// any other truthy `id` is kept as its JSON text, which no query accepts as a uuid, so
/// the prompt routes answer 500 as Python's do with `str()` of it.
pub(crate) fn daemon_project(cwd: &Path) -> Option<String> {
    let start = cwd.canonicalize().ok()?;
    let root = start
        .ancestors()
        .find(|dir| dir.join(".gobby").join("project.json").exists())?;
    let text = std::fs::read_to_string(root.join(".gobby").join("project.json")).ok()?;
    let Value::Object(document) = serde_json::from_str::<Value>(&text).ok()? else {
        return None;
    };
    match document.get("id")? {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        id if truthy(id) && !id.is_string() => Some(id.to_string()),
        _ => None,
    }
}

/// Python's truth value of a decoded JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(members) => !members.is_empty(),
    }
}

/// Python's `str.strip()` whitespace: Unicode White_Space plus U+001C through U+001F.
fn python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn python_strip(text: &str) -> &str {
    text.trim_matches(python_space)
}

/// `parse_frontmatter`'s delimiter scan: the raw content starts with `---`, its first
/// line strips to `---`, and a later line strips to `---`. No YAML is parsed.
fn opens_with_frontmatter(content: &str) -> bool {
    if !content.starts_with("---") {
        return false;
    }
    let Some(first_newline) = content.find('\n') else {
        return false;
    };
    python_strip(&content[..first_newline]) == "---"
        && content[first_newline + 1..]
            .split('\n')
            .any(|line| python_strip(line) == "---")
}

fn detail(status: StatusCode, message: &str) -> Response<Body> {
    json_response(status, json!({ "detail": message }))
}

/// Logs the cause and answers Python's generic 500, never echoing the error.
fn internal(action: &str, error: &Failure) -> Response<Body> {
    log::error!("gdaemon runtime: failed to {action}: {error}");
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

/// Percent-decodes a request path as the ASGI server does before routing: `%`
/// and two ASCII hex digits become their byte, anything else stays (so `%+1`
/// does), and invalid UTF-8 is replaced.
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| bytes.get(index + 1..index + 3))
            .flatten()
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The prompt name a detail, save or reset request addresses.
fn prompt_name(uri: &Uri) -> String {
    percent_decode(uri.path().strip_prefix(DETAIL_PREFIX).unwrap_or_default())
}

/// The bind for the optional daemon project, cast `::text::uuid` in SQL.
fn project_param(project: Option<&String>) -> &(dyn ToSql + Sync) {
    match project {
        Some(project) => project,
        None => &None::<String>,
    }
}

/// `PromptRecord.from_row`'s variables, read through Python's pool loader
/// (`_JsonContainerTextLoader`), which hands a jsonb container on as JSON text but
/// a jsonb scalar on decoded. So a container decodes once; a falsy scalar is no
/// variables; a non-empty string is decoded again by `json.loads`, to whatever it
/// holds, and fails when it holds no JSON; and a truthy number or `true` fails, as
/// `json.loads` of a non-string raises `TypeError`.
fn decode_variables(text: Option<String>) -> Result<Option<Value>, Failure> {
    let Some(text) = text else {
        return Ok(None);
    };
    let value: Value = serde_json::from_str(&text)?;
    match value {
        Value::Object(_) | Value::Array(_) => Ok(Some(value)),
        scalar if !truthy(&scalar) => Ok(None),
        Value::String(inner) => Ok(Some(serde_json::from_str(&inner)?)),
        _ => Err("prompt variables hold a non-string scalar".into()),
    }
}

/// One stored prompt row, as the routes read it.
struct Record {
    id: String,
    scope: String,
    description: String,
    content: String,
    version: String,
    variables: Option<Value>,
}

impl Record {
    const COLUMNS: &'static str = "id::text, scope, description, content, version, variables::text";

    fn from_row(row: &tokio_postgres::Row) -> Result<Self, Failure> {
        let version: Option<String> = row.try_get(4)?;
        Ok(Self {
            id: row.try_get(0)?,
            scope: row.try_get(1)?,
            description: row.try_get(2)?,
            content: row.try_get(3)?,
            // `row["version"] or "1.0"`.
            version: version
                .filter(|version| !version.is_empty())
                .unwrap_or_else(|| "1.0".to_owned()),
            variables: decode_variables(row.try_get(5)?)?,
        })
    }

    fn is_override(&self) -> bool {
        matches!(self.scope.as_str(), "global" | "project")
    }
}

async fn one_record(
    client: &impl GenericClient,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Option<Record>, Failure> {
    client
        .query_opt(sql, params)
        .await?
        .as_ref()
        .map(Record::from_row)
        .transpose()
}

/// `get_by_name`: the enabled record with project, then global, then bundled precedence.
async fn effective_record(
    client: &impl GenericClient,
    name: &str,
    project: Option<&String>,
) -> Result<Option<Record>, Failure> {
    let columns = Record::COLUMNS;
    match project {
        Some(project) => {
            let sql = format!(
                "SELECT {columns} FROM prompts \
                 WHERE name = $1 AND enabled = TRUE \
                   AND (project_id = $2::text::uuid OR project_id IS NULL) \
                 ORDER BY CASE scope WHEN 'project' THEN 1 WHEN 'global' THEN 2 WHEN 'bundled' THEN 3 END \
                 LIMIT 1"
            );
            one_record(client, &sql, &[&name, project]).await
        }
        None => {
            let sql = format!(
                "SELECT {columns} FROM prompts \
                 WHERE name = $1 AND enabled = TRUE AND project_id IS NULL \
                 ORDER BY CASE scope WHEN 'global' THEN 1 WHEN 'bundled' THEN 2 END \
                 LIMIT 1"
            );
            one_record(client, &sql, &[&name]).await
        }
    }
}

/// `get_override`: the editable override, enabled or not.
async fn override_record(
    client: &impl GenericClient,
    name: &str,
    project: Option<&String>,
) -> Result<Option<Record>, Failure> {
    let columns = Record::COLUMNS;
    match project {
        Some(project) => {
            let sql = format!(
                "SELECT {columns} FROM prompts \
                 WHERE name = $1 \
                   AND ((scope = 'project' AND project_id = $2::text::uuid) \
                        OR (scope = 'global' AND project_id IS NULL)) \
                 ORDER BY CASE scope WHEN 'project' THEN 1 WHEN 'global' THEN 2 END \
                 LIMIT 1"
            );
            one_record(client, &sql, &[&name, project]).await
        }
        None => {
            let sql = format!(
                "SELECT {columns} FROM prompts \
                 WHERE name = $1 AND scope = 'global' AND project_id IS NULL LIMIT 1"
            );
            one_record(client, &sql, &[&name]).await
        }
    }
}

/// `get_bundled`: the bundled row of `name`, ignoring overrides.
async fn bundled_record(
    client: &impl GenericClient,
    name: &str,
) -> Result<Option<Record>, Failure> {
    let sql = format!(
        "SELECT {} FROM prompts WHERE name = $1 AND scope = 'bundled' LIMIT 1",
        Record::COLUMNS
    );
    one_record(client, &sql, &[&name]).await
}

/// One list query parameter's FastAPI validation error, if it has one.
fn query_error(name: &str, raw: &str, ge: i128) -> Option<Value> {
    match parse_int(raw) {
        None => Some(json!({
            "type": "int_parsing",
            "loc": ["query", name],
            "msg": "Input should be a valid integer, unable to parse string as an integer",
            "input": raw,
        })),
        Some(value) if value < ge => Some(json!({
            "type": "greater_than_equal",
            "loc": ["query", name],
            "msg": format!("Input should be greater than or equal to {ge}"),
            "input": raw,
            "ctx": {"ge": ge},
        })),
        Some(_) => None,
    }
}

/// Pydantic's lax string-to-int: surrounding whitespace, an optional sign, digits with
/// single underscores between them, and an optional `.` followed by zeros only. A
/// value beyond `i128` saturates, which every bound below still orders correctly.
fn parse_int(raw: &str) -> Option<i128> {
    let text = raw.trim();
    let (negative, unsigned) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (unsigned, None),
    };
    if fraction.is_some_and(|zeros| zeros.is_empty() || zeros.bytes().any(|byte| byte != b'0')) {
        return None;
    }
    if whole.is_empty()
        || whole
            .split('_')
            .any(|group| group.is_empty() || !group.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let magnitude = whole
        .bytes()
        .filter(u8::is_ascii_digit)
        .fold(0_i128, |total, digit| {
            total
                .saturating_mul(10)
                .saturating_add(i128::from(digit - b'0'))
        });
    Some(if negative { -magnitude } else { magnitude })
}

/// The list paging: the last occurrence of each value wins, as Starlette's query
/// mapping does; a refusal is FastAPI's 422 list, limit before offset.
fn list_page(query: Option<&str>) -> Result<(i128, i128), Box<Response<Body>>> {
    let mut limit = None;
    let mut offset = None;
    for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "limit" => limit = Some(value.into_owned()),
            "offset" => offset = Some(value.into_owned()),
            _ => {}
        }
    }
    let errors: Vec<Value> = [("limit", &limit, 1), ("offset", &offset, 0)]
        .into_iter()
        .filter_map(|(name, raw, ge)| query_error(name, raw.as_deref()?, ge))
        .collect();
    if !errors.is_empty() {
        return Err(Box::new(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "detail": errors }),
        )));
    }
    let value =
        |raw: &Option<String>, default| raw.as_deref().and_then(parse_int).unwrap_or(default);
    Ok((value(&limit, 500), value(&offset, 0)))
}

pub(crate) async fn list(State(state): State<Arc<RuntimeState>>, uri: Uri) -> Response<Body> {
    let (limit, offset) = match list_page(uri.query()) {
        Ok(page) => page,
        Err(refusal) => return *refusal,
    };
    match list_body(&state, limit.min(1000), offset).await {
        Ok(body) => json_response(StatusCode::OK, body),
        Err(error) => internal("list prompts", &error),
    }
}

async fn list_body(state: &RuntimeState, limit: i128, offset: i128) -> Result<Value, Failure> {
    let page_limit = i64::try_from(limit)?;
    let page_offset = i64::try_from(offset)?;
    let (scope, filter): (&str, Vec<&(dyn ToSql + Sync)>) = match &state.project {
        Some(project) => (
            "(project_id = $1::text::uuid OR project_id IS NULL)",
            vec![project],
        ),
        None => ("project_id IS NULL", Vec::new()),
    };
    let (limit_at, offset_at) = (filter.len() + 1, filter.len() + 2);
    let mut paged = filter.clone();
    paged.extend([&page_limit as &(dyn ToSql + Sync), &page_offset]);
    let client = state.pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT name, scope, description, variables::text FROM prompts \
                 WHERE {scope} AND enabled = TRUE \
                 ORDER BY name ASC, scope ASC LIMIT ${limit_at} OFFSET ${offset_at}"
            ),
            &paged,
        )
        .await?;
    let total: i64 = client
        .query_one(
            &format!("SELECT COUNT(DISTINCT name) FROM prompts WHERE {scope} AND enabled = TRUE"),
            &filter,
        )
        .await?
        .try_get(0)?;

    // The first row per name supplies its description; any global or project row
    // marks the name overridden.
    let mut seen: std::collections::BTreeMap<String, (String, bool)> = Default::default();
    for row in &rows {
        let name: String = row.try_get(0)?;
        let scope: String = row.try_get(1)?;
        let description: String = row.try_get(2)?;
        decode_variables(row.try_get(3)?)?;
        let entry = seen.entry(name).or_insert((description, false));
        entry.1 |= matches!(scope.as_str(), "global" | "project");
    }
    let mut categories = Map::new();
    let prompts: Vec<Value> = seen
        .into_iter()
        .map(|(name, (description, has_override))| {
            let category = name.split_once('/').map_or("general", |(head, _)| head);
            let count = categories.entry(category.to_owned()).or_insert(json!(0));
            *count = json!(count.as_i64().unwrap_or_default() + 1);
            json!({
                "path": name,
                "description": description,
                "category": category,
                "source": if has_override { "overridden" } else { "bundled" },
                "has_override": has_override,
            })
        })
        .collect();
    Ok(json!({
        "prompts": prompts,
        "categories": categories,
        "total": total,
        "limit": page_limit,
        "offset": page_offset,
        "count": prompts.len(),
    }))
}

/// `_normalize_variable_spec`: a member's absence, not its null, takes the default.
fn variable_spec(spec: &Value) -> Value {
    match spec {
        Value::Null => json!({"type": "str", "required": false, "default": null}),
        Value::Object(members) => json!({
            "type": members.get("type").cloned().unwrap_or_else(|| json!("str")),
            "required": members.get("required").cloned().unwrap_or(json!(false)),
            "default": members.get("default").cloned().unwrap_or(Value::Null),
        }),
        other => json!({"type": "str", "required": false, "default": other}),
    }
}

pub(crate) async fn detail_route(
    State(state): State<Arc<RuntimeState>>,
    uri: Uri,
) -> Response<Body> {
    let name = prompt_name(&uri);
    match detail_body(&state, &name).await {
        Ok(Some(body)) => json_response(StatusCode::OK, body),
        Ok(None) => detail(StatusCode::NOT_FOUND, &format!("Prompt '{name}' not found")),
        Err(error) => internal("get prompt", &error),
    }
}

async fn detail_body(state: &RuntimeState, name: &str) -> Result<Option<Value>, Failure> {
    let client = state.pool.get().await?;
    let Some(record) = effective_record(&**client, name, state.project.as_ref()).await? else {
        return Ok(None);
    };
    let has_override = record.is_override();
    let bundled_content = if has_override {
        bundled_record(&**client, name)
            .await?
            .map(|bundled| bundled.content)
    } else {
        None
    };
    // `(record.variables or {}).items()`: falsy is empty, and a non-empty list has no
    // items, so it fails.
    let variables: Map<String, Value> = match record.variables {
        Some(Value::Object(members)) => members
            .iter()
            .map(|(key, spec)| (key.clone(), variable_spec(spec)))
            .collect(),
        Some(other) if truthy(&other) => return Err("prompt variables are not an object".into()),
        _ => Map::new(),
    };
    Ok(Some(json!({
        "path": name,
        "description": record.description,
        "content": record.content,
        "source": if has_override { "overridden" } else { "bundled" },
        "has_override": has_override,
        "bundled_content": bundled_content,
        "variables": variables,
    })))
}

/// The JSON save body. An absent member is `None`; `variables: Some(None)` is an
/// explicit null, which clears.
struct SaveRequest {
    content: String,
    description: Option<String>,
    version: Option<String>,
    variables: Option<Option<Value>>,
}

/// Parses strict UTF-8 JSON: `content` a string, `description` and `version` strings
/// when present, `variables` an object or null when present, unknown members ignored.
fn parse_save(body: &[u8]) -> Option<SaveRequest> {
    let text = std::str::from_utf8(body).ok()?;
    let Value::Object(mut members) = serde_json::from_str::<Value>(text).ok()? else {
        return None;
    };
    let Some(Value::String(content)) = members.remove("content") else {
        return None;
    };
    let mut text_member = |key: &str| match members.remove(key) {
        None => Some(None),
        Some(Value::String(text)) => Some(Some(text)),
        Some(_) => None,
    };
    let description = text_member("description")?;
    let version = text_member("version")?;
    let variables = match members.remove("variables") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(object @ Value::Object(_)) => Some(Some(object)),
        Some(_) => return None,
    };
    Some(SaveRequest {
        content,
        description,
        version,
        variables,
    })
}

pub(crate) async fn save(
    State(state): State<Arc<RuntimeState>>,
    uri: Uri,
    body: Bytes,
) -> Response<Body> {
    let Some(request) = parse_save(&body) else {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid prompt request");
    };
    if opens_with_frontmatter(&request.content) {
        return detail(StatusCode::BAD_REQUEST, FRONTMATTER_REFUSAL);
    }
    let content = python_strip(&request.content);
    if content.is_empty() {
        return detail(StatusCode::BAD_REQUEST, "Prompt content must not be empty");
    }
    match store(&state, &prompt_name(&uri), content, &request).await {
        Ok(()) => json_response(StatusCode::OK, json!({"ok": true})),
        Err(error) => internal("save prompt override", &error),
    }
}

/// `uuid5(uuid5(NAMESPACE_URL, "gobby:prompts"), "<name>:<scope>:<project or none>")`.
fn override_id(name: &str, scope: &str, project: Option<&String>) -> Uuid {
    let namespace = uuid5(&Uuid::NAMESPACE_URL, "gobby:prompts");
    let project = project.map_or("none", String::as_str);
    uuid5(&namespace, &format!("{name}:{scope}:{project}"))
}

fn uuid5(namespace: &Uuid, name: &str) -> Uuid {
    let mut hasher = Sha1::new();
    hasher.update(namespace.as_bytes());
    hasher.update(name.as_bytes());
    let digest = hasher.finish();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_sha1_bytes(bytes).into_uuid()
}

/// Updates the override, or inserts one, in one transaction. Each omitted field takes
/// the override's value, else the effective record's, else `""`, `"1.0"` and null.
async fn store(
    state: &RuntimeState,
    name: &str,
    content: &str,
    request: &SaveRequest,
) -> Result<(), Failure> {
    let project = state.project.as_ref();
    let mut client = state.pool.get().await?;
    let transaction = client.transaction().await?;
    let existing = override_record(&*transaction, name, project).await?;
    let effective = match &existing {
        Some(_) => None,
        None => effective_record(&*transaction, name, project).await?,
    };
    let inherited = existing.as_ref().or(effective.as_ref());
    let description = request
        .description
        .as_ref()
        .or(inherited.map(|record| &record.description))
        .cloned()
        .unwrap_or_default();
    let version = request
        .version
        .as_ref()
        .or(inherited.map(|record| &record.version))
        .cloned()
        .unwrap_or_else(|| "1.0".to_owned());
    let variables = match &request.variables {
        Some(variables) => variables.clone(),
        None => inherited.and_then(|record| record.variables.clone()),
    };
    // `json.dumps(variables) if variables else None`.
    let variables = variables
        .filter(truthy)
        .map(|variables| variables.to_string());

    match existing {
        Some(record) => {
            let updated = transaction
                .execute(
                    "UPDATE prompts SET description = $1, content = $2, version = $3, \
                     variables = $4::text::jsonb, updated_at = now() WHERE id = $5::text::uuid",
                    &[&description, &content, &version, &variables, &record.id],
                )
                .await?;
            if updated == 0 {
                return Err(format!("prompt {} not found", record.id).into());
            }
        }
        None => {
            let scope = if project.is_some() {
                "project"
            } else {
                "global"
            };
            let mut id = override_id(name, scope, project);
            let taken = transaction
                .query_opt(
                    "SELECT 1 FROM prompts WHERE id = $1::text::uuid",
                    &[&id.to_string()],
                )
                .await?;
            if taken.is_some() {
                id = Uuid::new_v4();
            }
            transaction
                .execute(
                    "INSERT INTO prompts (id, name, description, content, version, variables, \
                     scope, source_path, project_id, enabled) \
                     VALUES ($1::text::uuid, $2, $3, $4, $5, $6::text::jsonb, $7, NULL, \
                     $8::text::uuid, TRUE)",
                    &[
                        &id.to_string(),
                        &name,
                        &description,
                        &content,
                        &version,
                        &variables,
                        &scope,
                        project_param(project),
                    ],
                )
                .await?;
        }
    }
    transaction.commit().await?;
    Ok(())
}

pub(crate) async fn reset(State(state): State<Arc<RuntimeState>>, uri: Uri) -> Response<Body> {
    let name = prompt_name(&uri);
    match remove_override(&state, &name).await {
        Ok(true) => json_response(StatusCode::OK, json!({"ok": true})),
        Ok(false) => detail(StatusCode::NOT_FOUND, &format!("No override for '{name}'")),
        Err(error) => internal("delete prompt override", &error),
    }
}

/// `delete_override`: finds the override, then deletes it by id. A row gone by then
/// counts as no override.
async fn remove_override(state: &RuntimeState, name: &str) -> Result<bool, Failure> {
    let client = state.pool.get().await?;
    let Some(record) = override_record(&**client, name, state.project.as_ref()).await? else {
        return Ok(false);
    };
    let deleted = client
        .execute(
            "DELETE FROM prompts WHERE id = $1::text::uuid",
            &[&record.id],
        )
        .await?;
    Ok(deleted > 0)
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use http_body_util::BodyExt;
    use serde_json::json;

    use super::{
        list_page, opens_with_frontmatter, override_id, parse_int, percent_decode, python_strip,
    };

    #[test]
    fn override_ids_match_python_uuid5() {
        assert_eq!(
            override_id("area/fresh", "global", None).to_string(),
            "3e81fa4f-1f25-5b2f-8d43-3df6e1a39ae0"
        );
        assert_eq!(
            override_id(
                "é/x",
                "project",
                Some(&"0b1c2d3e-0000-4000-8000-000000000001".to_owned())
            )
            .to_string(),
            "c4e804c4-2777-5977-84b9-d95cf08a1ab4"
        );
    }

    #[test]
    fn frontmatter_needs_raw_opening_and_a_closing_line() {
        assert!(opens_with_frontmatter("---\na: 1\n---\nBody"));
        assert!(opens_with_frontmatter("--- \t\na: 1\n \u{1c}---\r\nBody"));
        assert!(!opens_with_frontmatter(" ---\na: 1\n---\nBody"));
        assert!(!opens_with_frontmatter("---\na: 1\nBody"));
        assert!(!opens_with_frontmatter("---"));
        assert!(!opens_with_frontmatter("----\n---\n"));
        assert_eq!(python_strip("\u{1f} body \u{a0}\n"), "body");
    }

    #[test]
    fn list_integers_follow_pydantic_lax_parsing() {
        let parsed: Vec<Option<i128>> = [
            "5", " 5 ", "+5", "-1", "05", "1_000", "5.0", "5.00", "1_0.0", "\u{a0}5", "5.", "5.5",
            "_5", "5_", "1__0", "", "+", "0x10", "1e3", "\u{ff15}", "5\u{1c}",
        ]
        .into_iter()
        .map(parse_int)
        .collect();
        assert_eq!(
            json!(parsed),
            json!([
                5, 5, 5, -1, 5, 1000, 5, 5, 10, 5, null, null, null, null, null, null, null, null,
                null, null, null
            ])
        );
        assert_eq!(
            parse_int("99999999999999999999999999999999999999999"),
            Some(i128::MAX)
        );
    }

    #[tokio::test]
    async fn list_query_refusals_are_fastapi_lists() {
        assert_eq!(
            list_page(Some("limit=0&limit=3&offset=1_0")).ok(),
            Some((3, 10))
        );
        assert_eq!(list_page(None).ok(), Some((500, 0)));
        let Err(refusal) = list_page(Some("limit=1&limit=0&offset=x")) else {
            panic!("limit 0 and offset x are refused");
        };
        assert_eq!(refusal.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = refusal
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("json"),
            json!({"detail": [
                {
                    "type": "greater_than_equal",
                    "loc": ["query", "limit"],
                    "msg": "Input should be greater than or equal to 1",
                    "input": "0",
                    "ctx": {"ge": 1},
                },
                {
                    "type": "int_parsing",
                    "loc": ["query", "offset"],
                    "msg": "Input should be a valid integer, unable to parse string as an integer",
                    "input": "x",
                },
            ]})
        );
    }

    #[test]
    fn paths_decode_percent_escapes_only() {
        assert_eq!(percent_decode("area%2Fx%20y+z"), "area/x y+z");
        assert_eq!(percent_decode("bad%zz%2"), "bad%zz%2");
        assert_eq!(percent_decode("%C3%A9%FF"), "é\u{fffd}");
        // Python's `unquote` needs two hex digits; a sign is not one.
        assert_eq!(percent_decode("a%+1x%-fy%+F"), "a%+1x%-fy%+F");
    }
}
