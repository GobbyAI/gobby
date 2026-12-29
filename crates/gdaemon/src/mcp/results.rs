//! Native paging and search for stored results shared with the worker.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use gobby_core::tool_results::{config, envelope, store};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

const PAGE_DEFAULT: u64 = 1_000;
const SEARCH_DEFAULT: u64 = 5;
const SEARCH_LIMIT: u64 = 50;
const PAGE_LIMIT: usize = 1_000_000 - envelope::WRAPPER_MUTATION_RESERVE;

pub(super) struct ResultsTools(pub Arc<Pool>);

struct ResultObject;

impl JsonSchema for ResultObject {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ResultObject".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({"type": "object"})
    }
}

impl ToolFamily for ResultsTools {
    fn server(&self) -> ToolServer {
        let id = json!({"type": "string", "minLength": 1, "maxLength": 64});
        let page = Arc::clone(&self.0);
        let search = Arc::clone(&self.0);
        ToolServer::new(
            "gobby-results",
            "Retrieve oversized MCP tool results by result_id",
            vec![
                ToolDefinition::from_input_schema(
                    "search_tool_result",
                    "Search chunks within one stored oversized tool result. Exact phrases must fit \
                     within one 2,000-character chunk; phrases spanning a chunk boundary do not match.",
                    json!({"type": "object", "properties": {
                        "result_id": id,
                        "query": {"type": "string", "minLength": 1, "maxLength": store::MAX_INTENT_CHARS},
                        "limit": {"type": "integer", "minimum": 1, "maximum": SEARCH_LIMIT, "default": SEARCH_DEFAULT}
                    }, "required": ["result_id", "query"]}),
                    move |context, args| {
                        let pool = Arc::clone(&search);
                        async move { Ok(serve(&pool, &context, &args, Operation::Search).await) }
                    },
                )
                .output_schema::<ResultObject>()
                .read_only(true),
                ToolDefinition::from_input_schema(
                    "get_tool_result",
                    "Read a bounded character slice from one stored oversized tool result. \
                     A limit above the live maximum (max_envelope_chars - 512) is clamped to it; \
                     page with next_offset. The default slice is 1000 characters.",
                    json!({"type": "object", "properties": {
                        "result_id": id,
                        "offset": {"type": "integer", "minimum": 0, "default": 0},
                        "limit": {"type": "integer", "minimum": 1, "maximum": PAGE_LIMIT, "default": PAGE_DEFAULT}
                    }, "required": ["result_id"]}),
                    move |context, args| {
                        let pool = Arc::clone(&page);
                        async move { Ok(serve(&pool, &context, &args, Operation::Page).await) }
                    },
                )
                .output_schema::<ResultObject>()
                .read_only(true),
            ],
        )
    }
}

enum Operation {
    Page,
    Search,
}

enum Request<'a> {
    Page { offset: u64, limit: u64 },
    Search { query: &'a str, limit: usize },
}

impl Operation {
    fn unavailable(&self) -> &'static str {
        match self {
            Self::Page => "tool result retrieval unavailable",
            Self::Search => "tool result search unavailable",
        }
    }

    fn parse<'a>(&self, args: &'a Value) -> Result<Request<'a>, String> {
        match self {
            Self::Page => {
                let offset = integer(args, "offset", 0).ok_or("offset must be non-negative")?;
                let limit = integer(args, "limit", PAGE_DEFAULT)
                    .filter(|&limit| limit > 0)
                    .ok_or("limit must be positive")?;
                Ok(Request::Page { offset, limit })
            }
            Self::Search => {
                let limit = integer(args, "limit", SEARCH_DEFAULT)
                    .filter(|limit| (1..=SEARCH_LIMIT).contains(limit))
                    .ok_or_else(|| format!("limit must be between 1 and {SEARCH_LIMIT}"))?;
                let query = args["query"].as_str().ok_or("query must be a string")?;
                if query.trim().is_empty() {
                    return Err("query must not be empty".into());
                }
                if query.chars().count() > store::MAX_INTENT_CHARS {
                    return Err(format!(
                        "query must be at most {} characters",
                        store::MAX_INTENT_CHARS
                    ));
                }
                Ok(Request::Search {
                    query,
                    limit: limit as usize,
                })
            }
        }
    }
}

fn integer(args: &Value, name: &str, default: u64) -> Option<u64> {
    args.get(name).map_or(Some(default), Value::as_u64)
}

fn result_id(value: &Value) -> Option<Uuid> {
    let value = value.as_str()?;
    Uuid::parse_str(value).ok().or_else(|| {
        // Python's UUID constructor also accepts mixed separators and braces around hex.
        let hex = value.replace("urn:", "").replace("uuid:", "");
        let hex = hex.trim_matches(['{', '}']).replace('-', "");
        (hex.len() == 32)
            .then(|| Uuid::parse_str(&hex).ok())
            .flatten()
    })
}

async fn serve(pool: &Pool, context: &ToolContext, args: &Value, operation: Operation) -> Value {
    let Ok(mut client) = pool.get().await else {
        return failure(operation.unavailable());
    };
    let Ok(mut source) = store::read_config(&**client).await else {
        return failure(operation.unavailable());
    };
    let Ok(cfg) = config::resolve(&mut source) else {
        return failure(operation.unavailable());
    };
    let retention = cfg.retention_days as i32;
    let budget = cfg.max_envelope_chars - envelope::WRAPPER_MUTATION_RESERVE;
    let not_found = || {
        failure(&format!(
            "result_id not found or expired ({retention}-day retention)"
        ))
    };

    let Some(id) = result_id(&args["result_id"]) else {
        return not_found();
    };
    let request = match operation.parse(args) {
        Ok(request) => request,
        Err(message) => return failure(&format!("invalid arguments: {message}")),
    };
    // The gateway supplies the verified dispatch project. No argument can override it.
    let Some(project) = context
        .project_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return not_found();
    };
    let response = match request {
        Request::Page { offset, limit } => {
            let limit = limit.min(budget as u64) as i32;
            store::result_page(&**client, id, project, retention, offset, limit)
                .await
                .map(|page| page.map(|page| page_response(&page, offset, budget)))
        }
        Request::Search { query, limit } => {
            search_response(&mut client, id, project, retention, query, limit, budget).await
        }
    };
    match response {
        Ok(Some(answer)) => answer,
        Ok(None) => not_found(),
        Err(_) => failure(operation.unavailable()),
    }
}

fn failure(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn page_response(page: &store::ResultPage, offset: u64, budget: usize) -> Value {
    let render = |content: &str, fitted: bool| {
        let end = offset + content.chars().count() as u64;
        let next =
            ((fitted && content.is_empty()) || end < page.stored_chars as u64).then_some(end);
        json!({"content": content, "offset": offset, "next_offset": next,
            "total_chars": page.total_chars, "stored_chars": page.stored_chars})
    };
    let full = render(&page.content, false);
    if envelope::response_size(&full) <= budget {
        return full;
    }
    let fitted = envelope::fit_text_to_budget(&page.content, |content| {
        envelope::response_size(&render(content, true)) <= budget
    });
    render(&fitted, true)
}

async fn search_response(
    client: &mut Client,
    id: Uuid,
    project: Uuid,
    retention: i32,
    query: &str,
    limit: usize,
    budget: usize,
) -> Result<Option<Value>, store::StoreError> {
    let canonical_id = id.to_string();
    let (total, hits) = match store::result_search(client, id, project, retention, query, limit)
        .await
    {
        Ok(Some(result)) => result,
        Ok(None) => return Ok(None),
        Err(store::StoreError::Database(error))
            if error
                .to_ascii_lowercase()
                .contains("could not parse query string") =>
        {
            let sanitized = gobby_core::search::sanitize_pg_search_query(query);
            let repr = super::py_text::str_repr(&sanitized);
            let message = format!(
                "Search query could not be parsed: {repr}. Simplify the query to plain words and retry."
            );
            let fitted = envelope::fit_text_to_budget(&message, |text| {
                envelope::response_size(&failure(text)) <= budget
            });
            return Ok(Some(failure(&fitted)));
        }
        Err(error) => return Err(error),
    };

    let render = |matches: &[Value]| json!({"result_id": canonical_id, "total_chars": total, "matches": matches});
    let render_hit = |hit: &envelope::IntentMatch, content: &str| {
        json!({"ordinal": hit.ordinal, "start_offset": hit.start, "end_offset": hit.end,
            "score": hit.score, "content": content})
    };
    let mut matches = Vec::with_capacity(hits.len());
    for hit in &hits {
        matches.push(render_hit(hit, &hit.text));
        if envelope::response_size(&render(&matches)) <= budget {
            continue;
        }
        matches.pop();
        let fitted = envelope::fit_text_to_budget(&hit.text, |content| {
            let mut candidate = matches.clone();
            candidate.push(render_hit(hit, content));
            envelope::response_size(&render(&candidate)) <= budget
        });
        if !fitted.is_empty() {
            matches.push(render_hit(hit, &fitted));
        }
        break;
    }
    Ok(Some(render(&matches)))
}
