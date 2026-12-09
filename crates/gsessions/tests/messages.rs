//! Ordinary rendered-message parity cases against the recorded Python corpus.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use anyhow::{Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, request::Parts};
use gobby_core::admission::{Admission, Caller};
use gobby_core::domain_error::DomainError;
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_sessions::mcp::{SERVER, SessionsTools};
use gobby_sessions::model::TaskRefs;
use gobby_sessions::ports::{DefinitionCapabilities, ProjectScope, TaskRead, Worktree};
use gobby_sessions::{SESSIONS, SessionServices, SessionsHost};
use serde_json::{Value, json};
use uuid::Uuid;

mod support;
use support::{MACHINE, PROJECT, USER, with_fixture};

const CORPUS: &str = include_str!("../../../tests/contracts/sessions_3b/cases/public.json");
const HTTP_ID: &str = "5a432ab1-5d66-5e26-a7ea-96ddc3fce52d";
const SEARCH_ID: &str = "8eaf614d-d321-5b67-b890-ce300288053f";
const OLDER_ID: &str = "58100000-0000-4000-9000-000000000020";
const TIMESTAMP: &str = "2026-01-01T00:00:00Z";

struct FixtureHome(PathBuf);

impl FixtureHome {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("session-messages-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let home = Self(root);
        fs::write(home.0.join("machine_id"), MACHINE.to_string())?;
        Ok(home)
    }
}

impl Drop for FixtureHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct Host(Option<SessionServices>);

impl SessionsHost for Host {
    fn session_services(&self) -> Option<SessionServices> {
        self.0.clone()
    }

    fn definitions(&self) -> Option<Arc<dyn DefinitionCapabilities>> {
        None
    }

    fn presents_recovery_key(&self, _parts: &Parts) -> bool {
        false
    }
}

struct SilentPublisher;

impl FramePublisher for SilentPublisher {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

fn services(pool: Arc<Pool>, home: &Path) -> Host {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(SilentPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    });
    Host(SessionServices::from_context(&context))
}

fn router(host: Host) -> Router {
    let router: Router<Host> = SESSIONS.router();
    router.with_state(host)
}

fn api_key() -> Caller {
    Caller::ApiKey {
        user_id: USER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: "synthetic-message-caller".into(),
    }
}

async fn rendered(router: &Router, id: &str, query: &str) -> Result<(u16, Value)> {
    let request = Request::builder()
        .uri(format!("/api/sessions/{id}/messages{query}"))
        .extension(Admission::Admitted(api_key()))
        .body(Body::empty())?;
    invoke(router.clone(), request).await
}

async fn invoke<S>(mut service: S, request: Request<Body>) -> Result<(u16, Value)>
where
    S: axum::ServiceExt<Request<Body>, Response = Response<Body>, Error = Infallible>,
{
    let response = service.call(request).await?;
    let status = response.status().as_u16();
    let body = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await?)?;
    Ok((status, body))
}

fn user_line(index: usize, timestamp: &str, content: &str) -> Value {
    json!({"type": "user", "uuid": format!("synthetic-{}", index + 1),
        "timestamp": timestamp, "message": {"role": "user", "content": content}})
}

fn write_lines(path: &Path, lines: impl IntoIterator<Item = Value>) -> Result<()> {
    let mut writer = BufWriter::new(File::create(path)?);
    for line in lines {
        serde_json::to_writer(&mut writer, &line)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    Ok(())
}

async fn seed_session(pool: &Pool, id: &str, seq: i32, path: &Path, created: &str) -> Result<()> {
    let id = Uuid::parse_str(id)?;
    let path = path.to_str().expect("fixture path is UTF-8");
    pool.get().await?.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, transcript_path, created_at)
         VALUES ($1, $2, $3, 'claude', $4, $5, 'active', $6, $7::text::timestamptz)",
        &[&id, &id.to_string(), &MACHINE, &PROJECT, &seq, &path, &created],
    ).await?;
    Ok(())
}

fn answer(corpus: &Value, name: &str, actual: &mut (u16, Value)) -> (u16, Value) {
    let record = &corpus[name]["response"];
    let expected = record["body"].clone();
    if actual.1["response_time_ms"].is_number() {
        actual.1["response_time_ms"] = expected["response_time_ms"].clone();
    }
    // The head capture aliases the synthetic row IDs; later captures preserve them.
    if name == "messages.head"
        && let Some(messages) = actual.1["messages"].as_array_mut()
    {
        for (index, message) in messages.iter_mut().enumerate() {
            if message["id"] == format!("{HTTP_ID}-user-{index}") {
                message["id"] = json!(format!("@alias:{}@", index + 1));
            }
        }
    }
    (
        record["status"].as_u64().expect("recorded HTTP status") as u16,
        expected,
    )
}

#[test]
fn message_windows_match_corpus() -> Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let names = [
        "messages.head",
        "messages.tail",
        "messages.offset",
        "messages.limit_low",
        "messages.limit_high",
        "messages.archive_fallback",
    ];
    let actual = with_fixture("active", async |pool, _| {
        let home = FixtureHome::new()?;
        let live = home.0.join("live.jsonl");
        write_lines(
            &live,
            [
                user_line(0, TIMESTAMP, "Synthetic question."),
                user_line(1, "2026-01-01T00:00:05Z", "Synthetic follow-up."),
            ],
        )?;
        seed_session(&pool, HTTP_ID, 10, &live, TIMESTAMP).await?;
        let pool = Arc::new(pool);
        let router = router(services(Arc::clone(&pool), &home.0));
        let mut actual = Vec::new();
        for query in [
            "",
            "?order=tail&limit=1",
            "?offset=1&limit=1",
            "?limit=0",
            "?limit=10000",
        ] {
            actual.push(rendered(&router, HTTP_ID, query).await?);
        }
        write_lines(
            &live,
            [
                user_line(0, TIMESTAMP, "Synthetic archived question."),
                user_line(1, TIMESTAMP, "Synthetic archived follow-up."),
            ],
        )?;
        let directory = home.0.join("session_transcripts");
        fs::create_dir(&directory)?;
        let archive = directory.join("synthetic-archived.jsonl.gz");
        let compressed = Command::new("gzip")
            .arg("-c")
            .arg(&live)
            .stdout(Stdio::from(File::create(archive)?))
            .status()?;
        ensure!(compressed.success(), "fixture compression failed");
        fs::remove_file(live)?;
        let id = Uuid::parse_str(HTTP_ID)?;
        pool.get().await?.execute("UPDATE sessions SET external_id = 'synthetic-archived', transcript_path = NULL WHERE id = $1", &[&id]).await?;
        actual.push(rendered(&router, HTTP_ID, "").await?);
        Ok(actual)
    })?;
    for (name, mut actual) in names.into_iter().zip(actual) {
        let expected = answer(&corpus, name, &mut actual);
        assert_eq!(actual, expected, "{name}");
    }
    Ok(())
}

struct NoTaskReads;

impl TaskRead for NoTaskReads {
    fn task_refs_by_session<'a>(
        &'a self,
        _ids: &'a [Uuid],
        _scope: ProjectScope,
    ) -> BoxFut<'a, Result<BTreeMap<Uuid, TaskRefs>, DomainError>> {
        Box::pin(async { Ok(BTreeMap::new()) })
    }
    fn sessions_with_task_refs(
        &self,
        _task_ref: i32,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<Vec<Uuid>, DomainError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn closed_task_count(
        &self,
        _session_id: Uuid,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async { Ok(0) })
    }
    fn checkout_worktree(
        &self,
        _session_id: Uuid,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<Option<Worktree>, DomainError>> {
        Box::pin(async { Ok(None) })
    }
}

fn tool_context() -> ToolContext {
    ToolContext {
        project_id: Some(PROJECT.to_string()),
        machine_id: Some(MACHINE.to_string()),
        caller: Some(ToolCaller::ApiKey {
            user_id: USER.to_string(),
        }),
        ..ToolContext::default()
    }
}

async fn search(registry: &ToolRegistry, args: Value) -> Value {
    match registry
        .call(SERVER, "search_session_messages", tool_context(), args)
        .await
    {
        Ok(result) => json!({"success": true, "result": result}),
        Err(error) => json!({"success": false, "error": error.to_string()}),
    }
}

#[test]
fn message_search_matches_python() -> Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let tied = &corpus["mcp_search_messages.tied_groups"];
    let continuation = &corpus["mcp_search_messages.continuation"];
    let first = &continuation["first_page"];
    let (actual, multi, next) = with_fixture("active", async |pool, _| {
        let home = FixtureHome::new()?;
        let path = home.0.join("search.jsonl");
        let lines = tied["fixture"]
            .as_array()
            .expect("recorded tied fixture")
            .iter()
            .enumerate()
            .map(|(index, line)| user_line(index, TIMESTAMP, line.as_str().expect("fixture text")));
        write_lines(&path, lines)?;
        seed_session(&pool, SEARCH_ID, 10, &path, TIMESTAMP).await?;
        seed_session(&pool, OLDER_ID, 11, &path, "2025-12-31T00:00:00Z").await?;
        let registry = ToolRegistry::new(vec![Box::new(SessionsTools::new(
            Arc::new(pool),
            Arc::new(NoTaskReads),
        ))])?;
        let full = search(&registry, tied["request"]["body"].clone()).await;
        let page = search(&registry, first["request"]["body"].clone()).await;
        let mut args = continuation["request"]["body"].clone();
        if let Some(cursor) = page["result"]["next_cursor"].as_str() {
            args["cursor"] = json!(cursor);
        }
        let rest = search(&registry, args).await;
        let mut filters =
            json!({"query": "tied", "project_id": PROJECT, "source": "claude", "limit": 4});
        let multi = search(&registry, filters.clone()).await;
        if let Some(cursor) = multi["result"]["next_cursor"].as_str() {
            filters["cursor"] = json!(cursor);
        }
        let next = search(&registry, filters).await;
        Ok(([full, page, rest], multi, next))
    })?;
    let expected = [
        tied["response"]["body"].clone(),
        first["response"]["body"].clone(),
        continuation["response"]["body"].clone(),
    ];
    assert_eq!(
        actual, expected,
        "tied chronological groups and continuation without duplication"
    );
    // Newest-created session first, then the older one; each keeps the recorded chronological groups.
    let mut all = tied["response"]["body"]["result"]["results"]
        .as_array()
        .expect("recorded search hits")
        .clone();
    for mut hit in all.clone() {
        hit["session_id"] = json!(OLDER_ID);
        let id = hit["message"]["id"]
            .as_str()
            .expect("recorded message ID")
            .replace(SEARCH_ID, OLDER_ID);
        hit["message"]["id"] = json!(id);
        all.push(hit);
    }
    assert_eq!(multi["result"]["results"], json!(&all[..4]));
    assert_eq!(multi["result"]["returned_count"], 4);
    assert_eq!(multi["result"]["truncated"], true);
    assert!(multi["result"]["next_cursor"].is_string());
    assert_eq!(next["result"]["results"], json!(&all[4..]));
    assert_eq!(next["result"]["returned_count"], 2);
    assert_eq!(next["result"]["truncated"], false);
    assert!(next["result"]["next_cursor"].is_null());
    Ok(())
}

#[test]
fn rendered_http_keeps_python_large_page() -> Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let record = &corpus["messages.large_page_degraded"];
    let padding_groups = record["fixture"]["padding_groups"]
        .as_u64()
        .expect("recorded padding groups") as usize;
    let padding_bytes = record["fixture"]["padding_bytes_per_group"]
        .as_u64()
        .expect("recorded padding bytes") as usize;
    let mut actual = with_fixture("active", async |pool, _| {
        let home = FixtureHome::new()?;
        let path = home.0.join("large.jsonl");
        let open = json!({"type": "assistant", "uuid": "synthetic-open", "timestamp": TIMESTAMP,
            "message": {"id": "synthetic-message", "role": "assistant", "content": [{"type": "tool_use", "id": "synthetic-tool", "name": "Bash", "input": {}}]}});
        let close = json!({"type": "user", "uuid": "synthetic-close", "timestamp": "2026-01-01T00:00:01Z",
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "synthetic-tool", "content": "finished"}]}});
        let padding = "x".repeat(padding_bytes);
        let middle = (0..205 + padding_groups).map(|index| {
            user_line(
                index,
                TIMESTAMP,
                if index < 205 {
                    "Synthetic intervening message."
                } else {
                    &padding
                },
            )
        });
        write_lines(
            &path,
            std::iter::once(open)
                .chain(middle)
                .chain(std::iter::once(close)),
        )?;
        seed_session(&pool, HTTP_ID, 10, &path, TIMESTAMP).await?;
        let router = router(services(Arc::new(pool), &home.0));
        rendered(&router, HTTP_ID, "?limit=10000").await
    })?;
    let expected = answer(&corpus, "messages.large_page_degraded", &mut actual);
    assert_eq!(
        actual, expected,
        "large page must retain the recorded degraded rendered window"
    );
    Ok(())
}
