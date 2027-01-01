//! The `search_session_messages` tool: Python's substring search over rendered transcript
//! groups, bounded per call and resumed through an opaque cursor.

use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE;
use gobby_core::mcp::{ToolContext, ToolError};
use gobby_core::postgres_pool::{Pool, TransactionError};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::mcp::{Transcripts, failed};
use crate::messages::{
    NO_READER, caller_refusal, default_full_content, local_machine, refused, tool_ref,
};
use crate::model::SessionRow;
use crate::rendered::{Snapshot, require_local};
use crate::transcript_service::RENDERED_LIMIT_MAX;
use crate::transcript_store::literal_row;
use crate::transcripts::search::{SearchMatch, search_rendered};
use crate::transcripts::window::{WindowOrder, WindowRequest};

/// Maximum rendered groups a search may scan across all session owners.
pub const SEARCH_GROUP_BUDGET: usize = 2000;
/// The sessions one multi-session call searches.
const MAX_SEARCH_SESSIONS: usize = 100;

const INVALID_CURSOR: &str = "invalid cursor";

/// Python's `list_newest_created` keyed page, ids only: `(created_at, id)` descending,
/// starting inclusively at the anchor when one is given.
const NEWEST_CREATED: &str = "SELECT id FROM sessions
    WHERE CASE WHEN $1::text = 'deleted' THEN status = 'deleted'
               ELSE status != 'deleted' AND ($1::text IS NULL OR status = $1::text) END
      AND ($2::text IS NULL OR project_id = $2::text::uuid)
      AND ($3::text IS NULL OR source = $3::text)
      AND ($4::timestamptz IS NULL OR created_at < $4::timestamptz
           OR (created_at = $4::timestamptz AND id <= $5::uuid))
    ORDER BY created_at DESC, id DESC
    LIMIT $6";

#[derive(Deserialize, JsonSchema)]
pub struct SearchArgs {
    pub query: String,
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    pub status: Option<String>,
    pub source: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default = "default_full_content")]
    pub full_content: bool,
    pub cursor: Option<String>,
}

fn default_limit() -> i64 {
    20
}

/// Python's `_encode_cursor`: urlsafe base64 of compact JSON, `session_id` first.
fn encode_cursor(session_id: &str, group: usize) -> String {
    let id = Value::from(session_id);
    URL_SAFE.encode(format!(r#"{{"session_id":{id},"group":{group}}}"#))
}

/// Python's `_decode_cursor`; every malformed cursor is `invalid cursor`.
fn decode_cursor(cursor: &str) -> Result<(String, usize), &'static str> {
    let raw = URL_SAFE.decode(cursor).map_err(|_| INVALID_CURSOR)?;
    let data: Value = serde_json::from_slice(&raw).map_err(|_| INVALID_CURSOR)?;
    let session = data.get("session_id").and_then(Value::as_str);
    let group = data
        .get("group")
        .and_then(Value::as_u64)
        .and_then(|group| usize::try_from(group).ok());
    match (session, group) {
        (Some(session), Some(group)) => Ok((session.to_owned(), group)),
        _ => Err(INVALID_CURSOR),
    }
}

/// Text filters as Python's truthiness reads them: an empty string is no filter.
fn filter(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// One call's scan state: the matches so far and the groups left to render.
struct Search {
    query: String,
    limit: usize,
    budget: usize,
    results: Vec<SearchMatch>,
    local: Option<Uuid>,
}

/// One session's scan, off the async runtime.
struct Scanned {
    found: Vec<SearchMatch>,
    budget: usize,
    resume: Option<usize>,
}

impl Search {
    /// Python's `_scan_session`: the group to resume from when the limit or the budget
    /// stopped the scan, `None` once the session is exhausted. `Err` is the call's
    /// refusal, a remote session or an unreadable transcript.
    async fn session(
        &mut self,
        transcripts: &Transcripts,
        id: Uuid,
        start: usize,
    ) -> Result<Result<Option<usize>, String>, ToolError> {
        let Some(row) = literal_row(&transcripts.pool, id).await.map_err(failed)? else {
            return Ok(Ok(None));
        };
        if let Err(error) = require_local(&row, self.local) {
            return Ok(Err(error));
        }
        let (host, config) = transcripts.host().ok_or_else(|| failed(NO_READER))?;
        let config = config.as_ref();
        let (live, archive) = (host.transcript_roots(config), host.archive_root(config));
        let query = self.query.clone();
        let remaining = self.limit.saturating_sub(self.results.len());
        let budget = self.budget;
        let scanned = host
            .blocking(move || scan(&row, &live, &archive, start, budget, &query, remaining))
            .await
            .map_err(failed)?;
        match scanned {
            Ok(scanned) => {
                self.budget = scanned.budget;
                self.results.extend(scanned.found);
                Ok(Ok(scanned.resume))
            }
            Err(error) => Ok(Err(error.to_string())),
        }
    }

    fn response(self, searched_sessions: usize, next_cursor: Option<String>) -> Value {
        json!({
            "query": self.query,
            "returned_count": self.results.len(),
            "results": self.results,
            "searched_sessions": searched_sessions,
            "limit": self.limit,
            "truncated": next_cursor.is_some(),
            "next_cursor": next_cursor,
        })
    }
}

/// Page one snapshot's groups head first from `start` within `budget`, matching each.
fn scan(
    row: &SessionRow,
    live: &[PathBuf],
    archive: &Path,
    start: usize,
    budget: usize,
    query: &str,
    remaining: usize,
) -> io::Result<Scanned> {
    let mut scanned = Scanned {
        found: Vec::new(),
        budget,
        resume: None,
    };
    let Some(snapshot) = Snapshot::open(row, live, archive)? else {
        return Ok(scanned);
    };
    let session = row.id.to_string();
    let page = usize::try_from(RENDERED_LIMIT_MAX).unwrap_or(usize::MAX);
    let mut group = start;
    let mut rendered = 0;
    while rendered < budget {
        let window = snapshot.window(WindowRequest {
            order: WindowOrder::Head,
            offset: group,
            limit: page.min(budget - rendered),
            max_span: None,
        })?;
        if window.groups.is_empty() {
            break;
        }
        rendered += window.returned_count;
        scanned.budget = budget.saturating_sub(rendered);
        for message in window.groups {
            group += 1;
            let left = remaining - scanned.found.len();
            scanned
                .found
                .extend(search_rendered(&session, [message], query, left));
            if scanned.found.len() >= remaining {
                scanned.resume = (group < window.total_groups).then_some(group);
                return Ok(scanned);
            }
        }
        if group >= window.total_groups {
            return Ok(scanned);
        }
    }
    scanned.resume = (scanned.budget == 0).then_some(group);
    Ok(scanned)
}

/// The newest-created page of session ids for the multi-session search.
async fn newest_created(
    pool: &Pool,
    args: &SearchArgs,
    anchor: Option<&SessionRow>,
) -> Result<Vec<Uuid>, TransactionError> {
    let status = filter(args.status.as_deref());
    let project = filter(args.project_id.as_deref());
    let source = filter(args.source.as_deref());
    let created_at = anchor.map(|row| row.created_at);
    let id = anchor.map(|row| row.id);
    let limit = i64::try_from(MAX_SEARCH_SESSIONS + 1).unwrap_or(i64::MAX);
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.query(
            NEWEST_CREATED,
            &[&status, &project, &source, &created_at, &id, &limit],
        )
        .await?
        .into_iter()
        .map(|row| Ok(row.try_get::<_, Uuid>(0)?))
        .collect()
    })
    .await
}

pub(crate) async fn search_session_messages(
    transcripts: Transcripts,
    ctx: ToolContext,
    args: SearchArgs,
) -> Result<Value, ToolError> {
    if let Some(refusal) = caller_refusal(&ctx) {
        return Ok(refusal);
    }
    let query = args.query.trim();
    if query.is_empty() {
        return Ok(refused("query must not be empty"));
    }
    if args.limit <= 0 {
        return Ok(refused("limit must be positive"));
    }
    let resume = match args.cursor.as_deref().map(decode_cursor).transpose() {
        Ok(resume) => resume,
        Err(error) => return Ok(refused(error)),
    };
    let pool = &transcripts.pool;
    let mut search = Search {
        query: query.to_owned(),
        limit: usize::try_from(args.limit).unwrap_or(usize::MAX),
        budget: SEARCH_GROUP_BUDGET,
        results: Vec::new(),
        local: local_machine(&ctx),
    };

    if let Some(reference) = filter(args.session_id.as_deref()) {
        let id = match tool_ref(pool, &ctx, reference).await? {
            Ok(id) => id,
            Err(envelope) => return Ok(envelope),
        };
        let session = id.to_string();
        let mut start = 0;
        if let Some((cursor_session, group)) = &resume {
            if *cursor_session != session {
                return Ok(refused("cursor belongs to another session"));
            }
            start = *group;
        }
        let next_cursor = match search.session(&transcripts, id, start).await? {
            Ok(resume) => resume.map(|group| encode_cursor(&session, group)),
            Err(error) => return Ok(refused(error)),
        };
        return Ok(search.response(1, next_cursor));
    }

    // Recency shifts with every write, so pages walk sessions newest-created first and
    // resume from the cursor session's (created_at, id) key.
    let anchor = match &resume {
        None => None,
        Some((session, _)) => {
            let row = match Uuid::parse_str(session) {
                Ok(id) => literal_row(pool, id).await.map_err(failed)?,
                Err(_) => None,
            };
            match row {
                Some(row) => Some(row),
                None => return Ok(refused("cursor session no longer exists")),
            }
        }
    };
    let ids = newest_created(pool, &args, anchor.as_ref())
        .await
        .map_err(failed)?;
    let mut start = match (&resume, ids.first()) {
        (Some((session, group)), Some(first)) if first.to_string() == *session => *group,
        _ => 0,
    };
    let mut searched_sessions = 0;
    let mut next_cursor = None;
    for (position, id) in ids.into_iter().enumerate() {
        if position == MAX_SEARCH_SESSIONS
            || search.results.len() >= search.limit
            || search.budget == 0
        {
            next_cursor = Some(encode_cursor(&id.to_string(), 0));
            break;
        }
        searched_sessions += 1;
        let resumed = match search.session(&transcripts, id, start).await? {
            Ok(resumed) => resumed,
            Err(error) => return Ok(refused(error)),
        };
        start = 0;
        if let Some(group) = resumed {
            next_cursor = Some(encode_cursor(&id.to_string(), group));
            break;
        }
    }
    Ok(search.response(searched_sessions, next_cursor))
}
