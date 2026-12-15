//! Native prompt routes: `GET /api/config/prompts`, and `GET`, `PUT` and `DELETE` on
//! `/api/config/prompts/{*path}`. The answers are Python's
//! (`src/gobby/servers/routes/configuration_prompts.py` over
//! `src/gobby/storage/prompts.py`), with the queries ported as written, except that a
//! save takes a JSON body: omitted fields inherit from the existing override, else the
//! effective record, and content that opens with a frontmatter block is refused. The
//! body's `description`, `version` and `variables` are stored, so one that holds a
//! non-finite number, a lone surrogate or U+0000, which PostgreSQL refuses, makes the body
//! invalid, unless the name or `content` has its own refusal, which comes first.
//!
//! The save body is bounded by axum's default extractor limit of 2 MiB: a larger body
//! answers 413, where Python has no bound.

use std::path::Path;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode, Uri};
use gobby_core::json;
use gobby_core::postgres_pool::Transaction;
use openssl::sha::Sha1;
use serde_json::{Map, Value, json};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::RuntimeState;
use crate::config::json_response;
use crate::prompt_variables::{self, BodyRefusal, Member, PyJson};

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

pub(crate) fn detail(status: StatusCode, message: &str) -> Response<Body> {
    json_response(status, json!({ "detail": message }))
}

/// Logs the cause and answers Python's generic 500, never echoing the error.
pub(crate) fn internal(action: &str, error: &Failure) -> Response<Body> {
    tracing::error!(target: "gobby.runtime", "failed to {action}: {error}");
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

/// Percent-decodes a request path as the ASGI server does before routing: `%`
/// and two ASCII hex digits become their byte, anything else stays (so `%+1`
/// does), and invalid UTF-8 is replaced.
pub(crate) fn percent_decode(raw: &str) -> String {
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

/// `PromptRecord.from_row`'s variables from the `variables::text` column at `index`.
fn row_variables(row: &tokio_postgres::Row, index: usize) -> Result<Option<PyJson>, Failure> {
    let text: Option<String> = row.try_get(index)?;
    prompt_variables::decode(text.as_deref())
}

/// One stored prompt row, as the routes read it.
struct Record {
    id: String,
    scope: String,
    description: String,
    content: String,
    version: String,
    variables: Option<PyJson>,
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
            variables: row_variables(row, 5)?,
        })
    }

    fn is_override(&self) -> bool {
        matches!(self.scope.as_str(), "global" | "project")
    }
}

/// The one read the record helpers run: on a pooled client for the read routes, or on the
/// guarded transaction for the writes.
trait RecordSource {
    async fn query_opt(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Failure>;
}

impl RecordSource for tokio_postgres::Client {
    async fn query_opt(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Failure> {
        Ok(tokio_postgres::Client::query_opt(self, sql, params).await?)
    }
}

impl RecordSource for Transaction<'_> {
    async fn query_opt(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Failure> {
        Ok(Transaction::query_opt(self, sql, params).await?)
    }
}

async fn one_record(
    client: &impl RecordSource,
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
    client: &impl RecordSource,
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
    client: &impl RecordSource,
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
async fn bundled_record(client: &impl RecordSource, name: &str) -> Result<Option<Record>, Failure> {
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
    let client = state.hub()?.get().await?;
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
        row_variables(row, 3)?;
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

pub(crate) async fn detail_route(
    State(state): State<Arc<RuntimeState>>,
    uri: Uri,
) -> Response<Body> {
    let name = prompt_name(&uri);
    match detail_body(&state, &name).await {
        Ok(Some(body)) => {
            let mut response = Response::new(Body::from(body));
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        }
        Ok(None) => detail(StatusCode::NOT_FOUND, &format!("Prompt '{name}' not found")),
        Err(error) => internal("get prompt", &error),
    }
}

/// The detail body as Starlette renders it, which refuses a non-finite float.
async fn detail_body(state: &RuntimeState, name: &str) -> Result<Option<String>, Failure> {
    let client = state.hub()?.get().await?;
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
    let quoted = |text: &str| json::quote(text, false);
    let variables = prompt_variables::detail_member(record.variables.as_ref())?;
    let source = if has_override {
        "overridden"
    } else {
        "bundled"
    };
    Ok(Some(format!(
        r#"{{"path":{},"description":{},"content":{},"source":"{source}","has_override":{has_override},"bundled_content":{},"variables":{variables}}}"#,
        quoted(name),
        quoted(&record.description),
        quoted(&record.content),
        bundled_content
            .as_deref()
            .map_or_else(|| "null".to_owned(), quoted),
    )))
}

/// The JSON save body, with only its `content` read. `unencodable` marks a `content`
/// that held a lone surrogate, kept with U+FFFD in its place, which UTF-8 cannot store.
struct SaveRequest {
    content: String,
    unencodable: bool,
    body: PyJson,
}

/// What a save stores from its body besides `content`. An absent member is `None`;
/// `variables: Some(None)` is an explicit null, which clears.
struct SaveMembers {
    description: Option<String>,
    version: Option<String>,
    variables: Option<Option<PyJson>>,
}

/// Why a save body is refused before anything is read or stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveRefusal {
    /// The body does not decode, or holds an integer past Python's digit limit:
    /// FastAPI's 400.
    Unreadable,
    /// 422.
    Invalid,
    /// A refusal Python's request model makes, whose 422 cannot render the refused
    /// input (a non-finite float or a lone surrogate in it): the global 500.
    Unrenderable,
}

/// Refuses a body whose member `name` holds a non-finite number, a lone surrogate or
/// U+0000. The warning names the member, never its value.
fn refuse_unstorable(name: &str) -> SaveRefusal {
    tracing::warn!(
        target: "gobby.runtime",
        "refused a prompt save: `{name}` holds a value PostgreSQL cannot store"
    );
    SaveRefusal::Invalid
}

/// Reads the body as FastAPI's `json.loads` of the request bytes does, nested to any
/// depth, and its `content`, a string. A `content` that holds a lone surrogate or U+0000
/// is read; the save refuses it.
fn parse_save(body: &[u8]) -> Result<SaveRequest, SaveRefusal> {
    let body = prompt_variables::loads_body(body).map_err(|refusal| match refusal {
        BodyRefusal::Unreadable => SaveRefusal::Unreadable,
        BodyRefusal::Malformed => SaveRefusal::Invalid,
    })?;
    // The request model's own refusals report the refused input: the whole body, or
    // the `content` member.
    let refuse_input = |renders: bool| {
        if renders {
            SaveRefusal::Invalid
        } else {
            SaveRefusal::Unrenderable
        }
    };
    if !body.is_object() {
        return Err(refuse_input(body.renders()));
    }
    let mut unencodable = false;
    let content = match body.member("content") {
        Member::Text(text) => text,
        Member::UnencodableText(text) => {
            unencodable = true;
            text
        }
        Member::Absent => return Err(refuse_input(body.renders())),
        _ => return Err(refuse_input(body.member_renders("content"))),
    };
    Ok(SaveRequest {
        content,
        unencodable,
        body,
    })
}

impl SaveRequest {
    /// `description` and `version`, strings when present, and `variables`, an object or
    /// null when present; unknown members are ignored. Python reads none of these. The
    /// save stores them, so one that holds a non-finite number, a lone surrogate or
    /// U+0000 is refused.
    fn members(&self) -> Result<SaveMembers, SaveRefusal> {
        let text_member = |key: &str| match self.body.member(key) {
            Member::Absent => Ok(None),
            Member::Text(text) if !text.contains('\0') => Ok(Some(text)),
            Member::Text(_) | Member::UnencodableText(_) => Err(refuse_unstorable(key)),
            _ => Err(SaveRefusal::Invalid),
        };
        Ok(SaveMembers {
            description: text_member("description")?,
            version: text_member("version")?,
            variables: match self.body.member("variables") {
                Member::Absent => None,
                Member::Null => Some(None),
                Member::Object(object) if object.storable() => Some(Some(object)),
                Member::Object(_) => return Err(refuse_unstorable("variables")),
                _ => return Err(SaveRefusal::Invalid),
            },
        })
    }
}

/// Whether FastAPI reads the body as JSON: a `content-type` whose media type, read as
/// `email.message` reads it (before any `;`, stripped, lowercased, exactly one `/`),
/// is `application/json` or `application/*+json`. A header value's bytes are Latin-1.
pub(crate) fn declares_json(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(CONTENT_TYPE) else {
        return false;
    };
    let value: String = value
        .as_bytes()
        .iter()
        .map(|&byte| char::from(byte))
        .collect();
    let media_type = python_strip(
        value
            .split_once(';')
            .map_or(value.as_str(), |(media_type, _)| media_type),
    )
    .to_lowercase();
    match media_type.split_once('/') {
        Some(("application", subtype)) if !subtype.contains('/') => {
            subtype == "json" || subtype.ends_with("+json")
        }
        _ => false,
    }
}

/// A body FastAPI does not read as JSON reaches the request model as bytes, which it
/// refuses; its 422 renders those bytes as UTF-8 text, so bytes that are not UTF-8
/// cannot render. An empty body is a missing one.
fn refuse_unread_body(body: &[u8]) -> SaveRefusal {
    if body.is_empty() || std::str::from_utf8(body).is_ok() {
        SaveRefusal::Invalid
    } else {
        SaveRefusal::Unrenderable
    }
}

fn refused(refusal: SaveRefusal) -> Response<Body> {
    match refusal {
        SaveRefusal::Unreadable => detail(
            StatusCode::BAD_REQUEST,
            "There was an error parsing the body",
        ),
        SaveRefusal::Invalid => detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid prompt request"),
        SaveRefusal::Unrenderable => {
            tracing::error!(
                target: "gobby.runtime",
                "a refused prompt save body does not render"
            );
            unhandled()
        }
    }
}

/// The 500 of Python's global handler, for an error no route catches. Its keys are in
/// Python's order.
pub(crate) fn unhandled() -> Response<Body> {
    let mut response = Response::new(Body::from(
        r#"{"status":"error","message":"Internal server error","error_logged":true}"#,
    ));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// A save that passed every check made before the store: the name, the stripped content
/// and the body's other members.
struct Accepted {
    name: String,
    content: String,
    members: SaveMembers,
}

/// The save's checks before anything is read or stored, as the refusal it answers.
/// Python's save reads only the name and `content`, so each refusal of those comes before
/// one of the body's other members.
fn accept(uri: &Uri, headers: &HeaderMap, body: &[u8]) -> Result<Accepted, Box<Response<Body>>> {
    let refuse = |refusal| Box::new(refused(refusal));
    let parsed = if declares_json(headers) {
        parse_save(body)
    } else {
        Err(refuse_unread_body(body))
    };
    let request = parsed.map_err(refuse)?;
    if opens_with_frontmatter(&request.content) {
        return Err(Box::new(detail(
            StatusCode::BAD_REQUEST,
            FRONTMATTER_REFUSAL,
        )));
    }
    let content = python_strip(&request.content);
    if content.is_empty() {
        return Err(Box::new(detail(
            StatusCode::BAD_REQUEST,
            "Prompt content must not be empty",
        )));
    }
    let name = prompt_name(uri);
    // Python's query or write of such text raises, which is its 500.
    if request.unencodable || content.contains('\0') || name.contains('\0') {
        return Err(Box::new(internal(
            "save prompt override",
            &"the name or content holds a lone surrogate or U+0000, which PostgreSQL cannot store"
                .into(),
        )));
    }
    Ok(Accepted {
        content: content.to_owned(),
        members: request.members().map_err(refuse)?,
        name,
    })
}

/// Saves the override.
pub(crate) async fn save(
    State(state): State<Arc<RuntimeState>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let accepted = match accept(&uri, &headers, &body) {
        Ok(accepted) => accepted,
        Err(refusal) => return *refusal,
    };
    match store(&state, &accepted.name, &accepted.content, &accepted.members).await {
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
    members: &SaveMembers,
) -> Result<(), Failure> {
    let project = state.project.as_ref();
    state
        .hub()?
        .transaction(None, async |tx| {
            store_in(tx, name, content, members, project).await
        })
        .await
}

/// [`store`]'s reads and write, on the guarded transaction.
async fn store_in(
    transaction: &Transaction<'_>,
    name: &str,
    content: &str,
    members: &SaveMembers,
    project: Option<&String>,
) -> Result<(), Failure> {
    let existing = override_record(transaction, name, project).await?;
    let effective = match &existing {
        Some(_) => None,
        None => effective_record(transaction, name, project).await?,
    };
    let inherited = existing.as_ref().or(effective.as_ref());
    let description = members
        .description
        .as_ref()
        .or(inherited.map(|record| &record.description))
        .cloned()
        .unwrap_or_default();
    let version = members
        .version
        .as_ref()
        .or(inherited.map(|record| &record.version))
        .cloned()
        .unwrap_or_else(|| "1.0".to_owned());
    // `json.dumps(variables) if variables else None`, of the body's variables when it
    // has the member, else of the inherited record's.
    let variables = prompt_variables::stored(match &members.variables {
        Some(variables) => variables.as_ref(),
        None => inherited.and_then(|record| record.variables.as_ref()),
    })?;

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
/// counts as no override. Both run on the guarded transaction.
async fn remove_override(state: &RuntimeState, name: &str) -> Result<bool, Failure> {
    let project = state.project.as_ref();
    state
        .hub()?
        .transaction(None, async |tx| {
            let Some(record) = override_record(tx, name, project).await? else {
                return Ok(false);
            };
            let deleted = tx
                .execute(
                    "DELETE FROM prompts WHERE id = $1::text::uuid",
                    &[&record.id],
                )
                .await?;
            Ok(deleted > 0)
        })
        .await
}

#[path = "prompts/check.rs"]
mod check;
pub(crate) use check::{check_proxied, is_write};

#[cfg(test)]
#[path = "prompts/tests.rs"]
mod tests;
