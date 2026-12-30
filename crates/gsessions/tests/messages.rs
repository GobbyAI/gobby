//! Ordinary rendered-message parity cases against the recorded Python corpus.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, request::Parts};
use gobby_core::admission::{Admission, Caller, Confinement};
use gobby_core::domain_error::DomainError;
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_sessions::git_views::{CheckoutRead, CheckoutSession, Workspace};
use gobby_sessions::mcp::{SERVER, SessionsTools};
use gobby_sessions::model::TaskRefs;
use gobby_sessions::owner::{
    OwnerChannel, OwnerChannelPort, OwnerCommits, OwnerMessages, OwnerReply, OwnerSummary,
    OwnerUnavailable, owner_unavailable_message,
};
use gobby_sessions::ports::{DefinitionCapabilities, ProjectScope, TaskRead};
use gobby_sessions::register::{Registration, register_session_in};
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_sessions::{SESSIONS, SessionServices, SessionsHost};
use serde_json::{Value, json};
use uuid::Uuid;

mod support;
use support::{MACHINE, PROJECT, USER, with_session};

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
        fs::create_dir_all(home.transcript(""))?;
        Ok(home)
    }

    /// `name` in the folder Claude Code keeps its transcripts in.
    fn transcript(&self, name: &str) -> PathBuf {
        self.0.join(".claude/projects").join(name)
    }

    /// A host that takes this folder for both the daemon's home and the user's.
    fn host(&self, pool: &Arc<Pool>) -> TranscriptHost {
        TranscriptHost::new(Arc::clone(pool), self.0.clone()).with_user_home(self.0.clone())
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

fn services(pool: Arc<Pool>, home: &FixtureHome) -> Host {
    let transcripts = home.host(&pool);
    services_on(pool, &home.0, transcripts)
}

fn services_on(
    pool: Arc<Pool>,
    home: &Path,
    transcripts: impl Into<Option<TranscriptHost>>,
) -> Host {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    if let Some(transcripts) = transcripts.into() {
        extensions.insert(transcripts);
    }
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
        extensions,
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
    let actual = with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let live = home.transcript("live.jsonl");
        write_lines(
            &live,
            [
                user_line(0, TIMESTAMP, "Synthetic question."),
                user_line(1, "2026-01-01T00:00:05Z", "Synthetic follow-up."),
            ],
        )?;
        seed_session(&pool, HTTP_ID, 10, &live, TIMESTAMP).await?;
        let pool = Arc::new(pool);
        let router = router(services(Arc::clone(&pool), &home));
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
        archive(&home, "synthetic-archived", &live)?;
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

#[test]
fn flat_messages_filter_role_before_paging() -> Result<()> {
    with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let live = home.transcript("flat.jsonl");
        write_lines(
            &live,
            [
                user_line(0, TIMESTAMP, "First question."),
                json!({"type": "assistant", "uuid": "synthetic-2", "timestamp": TIMESTAMP,
                       "message": {"role": "assistant", "id": "synthetic-reply",
                                   "content": [{"type": "text", "text": "A reply."}]}}),
                user_line(2, TIMESTAMP, "Second question."),
            ],
        )?;
        let registration = Registration {
            external_id: "synthetic-flat",
            source: "claude",
            machine_id: MACHINE,
            project_id: PROJECT,
            transcript_path: Some(live.to_str().expect("UTF-8 fixture path")),
            git_branch: None,
            parent_session_id: None,
            agent_run_id: None,
            agent_depth: 0,
            sandbox_enabled: None,
            sandbox_policy_hash: None,
        };
        let row = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(register_session_in(tx, &registration).await?)
            })
            .await?;
        let id = row.id.to_string();
        let router = router(services(Arc::new(pool), &home));
        let (status, reply) =
            rendered(&router, &id, "?flat=true&role=user&offset=1&limit=1").await?;
        assert_eq!(status, 200);
        assert_eq!(reply["format"], "flat");
        assert_eq!(reply["status"], "success");
        assert_eq!(reply["total_count"], 3);
        let messages = reply["messages"].as_array().expect("flat message rows");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["session_id"], id);
        assert_eq!(messages[0]["message_index"], 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Second question.");
        Ok(())
    })
}

#[test]
fn flat_messages_reject_an_unrecognized_role() -> Result<()> {
    with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let router = router(services(Arc::new(pool), &home));
        let (status, _) = rendered(&router, HTTP_ID, "?flat=true&role=unknown").await?;
        assert_eq!(status, 422);
        Ok(())
    })
}

struct NoCheckouts;

impl CheckoutRead for NoCheckouts {
    fn isolated_workspace(
        &self,
        _: CheckoutSession,
        _: ProjectScope,
    ) -> BoxFut<'_, Result<Vec<Workspace>, DomainError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn primary_checkout(
        &self,
        _: Uuid,
        _: Uuid,
    ) -> BoxFut<'_, Result<Option<PathBuf>, DomainError>> {
        Box::pin(async { Ok(None) })
    }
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
    fn closed_task_count(
        &self,
        _session_id: Uuid,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async { Ok(0) })
    }
}

fn tools_on(
    pool: Arc<Pool>,
    transcripts: impl Into<Option<TranscriptHost>>,
) -> Result<ToolRegistry> {
    let mut tools = SessionsTools::new(pool, Arc::new(NoTaskReads), Arc::new(NoCheckouts), || {
        Ok(MACHINE.to_string())
    });
    if let Some(transcripts) = transcripts.into() {
        tools = tools.with_transcripts(Arc::new(transcripts));
    }
    Ok(ToolRegistry::new(vec![Box::new(tools)])?)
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
    let (actual, multi, next) = with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let path = home.transcript("search.jsonl");
        let lines = tied["fixture"]
            .as_array()
            .expect("recorded tied fixture")
            .iter()
            .enumerate()
            .map(|(index, line)| user_line(index, TIMESTAMP, line.as_str().expect("fixture text")));
        write_lines(&path, lines)?;
        seed_session(&pool, SEARCH_ID, 10, &path, TIMESTAMP).await?;
        seed_session(&pool, OLDER_ID, 11, &path, "2025-12-31T00:00:00Z").await?;
        let pool = Arc::new(pool);
        let host = home.host(&pool);
        let registry = tools_on(pool, host)?;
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
    let mut actual = with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let path = home.transcript("large.jsonl");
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
        let router = router(services(Arc::new(pool), &home));
        rendered(&router, HTTP_ID, "?limit=10000").await
    })?;
    let expected = answer(&corpus, "messages.large_page_degraded", &mut actual);
    assert_eq!(
        actual, expected,
        "large page must retain the recorded degraded rendered window"
    );
    Ok(())
}

const REMOTE: &str = "21000000-0000-4000-8000-0000000000a7";
const RECORDED_LOCAL: &str = "21000000-0000-4000-8000-000000000002";
const OWNER_ID: &str = "7a9ac009-d6b5-5618-9e8a-90a42ce19dc3";
const TOOL_OWNER_ID: &str = "804b5a52-de07-580b-9b8e-6b645243d46f";
const TOOL_ID: &str = "aba8107c-a762-5bbd-895a-991ba20007c9";
const MALFORMED_ID: &str = "4ba2a9d5-3496-56f2-a282-6aab728e0fa7";
const SAME_ID: &str = "ec143495-dd3d-52c7-bc1f-6e0187d4b041";
const FOREIGN_REMOTE_ID: &str = "58100000-0000-4000-9000-000000000021";
const FOREIGN_PROJECT: &str = "58100000-0000-4000-9000-000000000022";
const UNKNOWN_ID: &str = "58100000-0000-4000-9000-000000000023";

/// A recorded case whose native answer differs from Python's on purpose (D84). The
/// test reads the candidate answer from the record and checks Python's recorded status.
struct DeclaredDivergence {
    case: &'static str,
    python_status: u64,
    candidate: &'static str,
}

/// B9 with no local machine identity.
const UNAVAILABLE_LOCAL: DeclaredDivergence = DeclaredDivergence {
    case: "messages.unavailable_local_machine",
    python_status: 500,
    candidate: "candidate_response",
};

/// S3: Python serves a confined browser another project's hub-local session; the scoped
/// native read answers 404. The confined GET stays on Python until the operator decides.
const CONFINED_FOREIGN: DeclaredDivergence = DeclaredDivergence {
    case: "messages.confined_foreign_project",
    python_status: 200,
    candidate: "candidate_response",
};

/// The divergence's native answer, after checking Python's recorded status. Recorded
/// IDs of the synthetic local machine are replaced by this fixture's.
fn declared(corpus: &Value, divergence: &DeclaredDivergence) -> Result<(u16, Value)> {
    let case = &corpus[divergence.case];
    assert_eq!(
        case["response"]["status"].as_u64(),
        Some(divergence.python_status),
        "{}: the recorded Python answer the divergence declares",
        divergence.case
    );
    let candidate = &case[divergence.candidate];
    let body = candidate["body"]
        .to_string()
        .replace(RECORDED_LOCAL, &MACHINE.to_string());
    Ok((
        u16::try_from(candidate["status"].as_u64().expect("candidate status"))?,
        serde_json::from_str(&body)?,
    ))
}

/// Reader-I/O probe: a transcript the daemon user cannot open. A route that opens it
/// fails; one that refuses first never meets it. Stat stays possible and is not observed.
fn deny_read(path: &Path) -> Result<Option<File>> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o000))?;
        Ok(None)
    }
    #[cfg(windows)]
    {
        let lock = File::options().read(true).share_mode(0).open(path)?;
        Ok(Some(lock))
    }
}

fn unreadable(home: &FixtureHome, name: &str) -> Result<(PathBuf, Option<File>)> {
    let path = home.transcript(name);
    write_lines(&path, [user_line(0, TIMESTAMP, "Synthetic unreadable.")])?;
    let lock = deny_read(&path)?;
    Ok((path, lock))
}

fn readable(home: &FixtureHome, name: &str) -> Result<PathBuf> {
    let path = home.transcript(name);
    write_lines(
        &path,
        [
            user_line(0, TIMESTAMP, "Synthetic question."),
            user_line(1, "2026-01-01T00:00:05Z", "Synthetic follow-up."),
        ],
    )?;
    Ok(path)
}

/// Store `live` as the archived transcript of the session with this external ID.
fn archive(home: &FixtureHome, external_id: &str, live: &Path) -> Result<()> {
    let directory = home.0.join("session_transcripts");
    fs::create_dir(&directory)?;
    let archive = directory.join(format!("{external_id}.jsonl.gz"));
    let compressed = Command::new("gzip")
        .arg("-c")
        .arg(live)
        .stdout(Stdio::from(File::create(archive)?))
        .status()?;
    ensure!(compressed.success(), "fixture compression failed");
    Ok(())
}

async fn seed_owned(
    pool: &Pool,
    id: &str,
    seq: i32,
    machine: &str,
    project: &str,
    path: &Path,
) -> Result<()> {
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ('{REMOTE}', 'synthetic-remote', '{USER}') ON CONFLICT (id) DO NOTHING;
         INSERT INTO projects (id, name)
         VALUES ('{FOREIGN_PROJECT}', 'synthetic-foreign') ON CONFLICT (id) DO NOTHING;
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                               status, transcript_path, created_at)
         VALUES ('{id}', '{id}', '{machine}', 'claude', '{project}', {seq}, 'active',
                 '{path}', '{TIMESTAMP}'::timestamptz);",
            path = path.to_str().expect("fixture path is UTF-8"),
        ))
        .await?;
    Ok(())
}

async fn rendered_as(router: &Router, id: &str, caller: Caller) -> Result<(u16, Value)> {
    let request = Request::builder()
        .uri(format!("/api/sessions/{id}/messages"))
        .extension(Admission::Admitted(caller))
        .body(Body::empty())?;
    invoke(router.clone(), request).await
}

/// Masks the per-request timing and aliases `{id}-user-{n}` message IDs as recorded.
fn as_recorded(mut answer: (u16, Value), id: &str) -> (u16, Value) {
    if answer.1["response_time_ms"].is_number() {
        answer.1["response_time_ms"] = json!("@mask@");
    }
    if let Some(messages) = answer.1["messages"].as_array_mut() {
        for (index, message) in messages.iter_mut().enumerate() {
            if message["id"] == format!("{id}-user-{index}") {
                message["id"] = json!(format!("@alias:{}@", index + 1));
            }
        }
    }
    answer
}

async fn tool(registry: &ToolRegistry, name: &str, args: Value) -> Value {
    match registry.call(SERVER, name, tool_context(), args).await {
        Ok(result) => result,
        Err(error) => json!({"tool_error": error.to_string()}),
    }
}

/// With no local machine identity no owner can be told apart, so the read is refused
/// before reader I/O. A known remote owner is served instead (B9): see
/// `messages_serve_a_remote_owner`.
#[test]
fn messages_without_local_identity_refuse_before_reader_io() -> Result<()> {
    // sessions.machine_id is NOT NULL, so Python's `unassigned` owner cannot be seeded here.
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let unavailable = declared(&corpus, &UNAVAILABLE_LOCAL)?;
    let (missing_local, control) = with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let (probe, _read_denial) = unreadable(&home, "remote.jsonl")?;
        seed_owned(&pool, OWNER_ID, 10, REMOTE, &PROJECT.to_string(), &probe).await?;
        seed_owned(
            &pool,
            HTTP_ID,
            11,
            &MACHINE.to_string(),
            &PROJECT.to_string(),
            &probe,
        )
        .await?;
        let pool = Arc::new(pool);
        let served = router(services(Arc::clone(&pool), &home));
        // Control: the local owner's read meets the probe, so a refusal below comes first.
        let control = rendered_as(&served, HTTP_ID, api_key()).await?;
        // A second daemon home with no machine identity file.
        let bare = FixtureHome::new()?;
        fs::remove_file(bare.0.join("machine_id"))?;
        let bare_router = router(services(Arc::clone(&pool), &bare));
        let missing_local = rendered_as(&bare_router, OWNER_ID, api_key()).await?;
        Ok((missing_local, control))
    })?;
    assert_eq!(
        missing_local, unavailable,
        "no local machine identity: explicit 403 naming `unavailable`"
    );
    assert!(
        control.0 >= 500,
        "probe control: a local owner's read meets the unreadable transcript, got {control:?}"
    );
    Ok(())
}

#[test]
fn messages_confined_foreign_project_returns_not_found() -> Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let not_found = declared(&corpus, &CONFINED_FOREIGN)?;
    let same = &corpus["messages.confined_same_project"]["response"];
    let same = (
        u16::try_from(same["status"].as_u64().expect("recorded status"))?,
        same["body"].clone(),
    );
    let confined = Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    });
    let (foreign, foreign_remote, control, unknown, open) = with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let live = readable(&home, "foreign.jsonl")?;
        let (probe, _read_denial) = unreadable(&home, "foreign-remote.jsonl")?;
        let own = readable(&home, "same.jsonl")?;
        // Python serves this readable hub-local transcript to the confined caller.
        seed_owned(
            &pool,
            HTTP_ID,
            10,
            &MACHINE.to_string(),
            FOREIGN_PROJECT,
            &live,
        )
        .await?;
        // Remote-owned and unreadable too: project scope answers before ownership and I/O.
        seed_owned(
            &pool,
            FOREIGN_REMOTE_ID,
            11,
            REMOTE,
            FOREIGN_PROJECT,
            &probe,
        )
        .await?;
        seed_owned(
            &pool,
            SAME_ID,
            12,
            &MACHINE.to_string(),
            &PROJECT.to_string(),
            &own,
        )
        .await?;
        let router = router(services(Arc::new(pool), &home));
        let foreign = rendered_as(&router, HTTP_ID, confined.clone()).await?;
        let foreign_remote = rendered_as(&router, FOREIGN_REMOTE_ID, confined.clone()).await?;
        let control = rendered_as(&router, SAME_ID, confined.clone()).await?;
        let unknown = rendered_as(&router, UNKNOWN_ID, confined.clone()).await?;
        let open = rendered_as(&router, UNKNOWN_ID, api_key()).await?;
        Ok((foreign, foreign_remote, control, unknown, open))
    })?;
    let empty = &corpus["messages.unknown_session"]["response"]["body"];
    assert_eq!(
        (open.0, &open.1["messages"], &open.1["total_count"]),
        (200, &empty["messages"], &empty["total_count"]),
        "control: any other caller reads an unknown session as Python's empty list"
    );
    assert_eq!(
        unknown, not_found,
        "unknown session: the same 404, so the answer never shows which sessions exist"
    );
    assert_eq!(foreign, not_found, "foreign project: scoped 404");
    assert_eq!(
        foreign_remote, not_found,
        "foreign and remote: scope answers before the machine check and reader I/O"
    );
    assert_eq!(
        as_recorded(control, SAME_ID),
        same,
        "same-project control: the confined caller reads its own project's session"
    );
    Ok(())
}

#[test]
fn message_read_checks_scope_before_reader_io() -> Result<()> {
    let corpus: Value = serde_json::from_str(CORPUS)?;
    let body = |name: &str| -> Result<Value> {
        let text = corpus[name]["response"]["body"]
            .to_string()
            .replace(RECORDED_LOCAL, &MACHINE.to_string());
        Ok(serde_json::from_str(&text)?)
    };
    let expected = [
        body("mcp_get_messages.machine_refusal")?,
        body("mcp_search_messages.machine_refusal")?,
        body("mcp_search_messages.foreign_cursor")?,
        body("mcp_search_messages.malformed_cursor")?,
        body("mcp_get_messages.limit_low")?["result"].clone(),
    ];
    let foreign_cursor = corpus["mcp_search_messages.foreign_cursor"]["request"]["body"].clone();
    let malformed = corpus["mcp_search_messages.malformed_cursor"]["request"]["arguments"].clone();
    let (actual, control) = with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let (probe, _read_denial) = unreadable(&home, "probe.jsonl")?;
        let live = readable(&home, "live.jsonl")?;
        let local = MACHINE.to_string();
        let project = PROJECT.to_string();
        seed_owned(&pool, TOOL_OWNER_ID, 10, REMOTE, &project, &probe).await?;
        seed_owned(&pool, MALFORMED_ID, 11, &local, &project, &probe).await?;
        seed_owned(&pool, OLDER_ID, 12, &local, &project, &probe).await?;
        seed_owned(&pool, TOOL_ID, 13, &local, &project, &live).await?;
        let pool = Arc::new(pool);
        let host = home.host(&pool);
        let registry = tools_on(pool, host)?;
        let mut foreign = foreign_cursor.clone();
        // The recorded cursor names another session; this session's transcript is the probe.
        foreign["session_id"] = json!(OLDER_ID);
        let actual = [
            tool(
                &registry,
                "get_session_messages",
                json!({"session_id": TOOL_OWNER_ID}),
            )
            .await,
            tool(
                &registry,
                "search_session_messages",
                json!({"query": "synthetic", "session_id": TOOL_OWNER_ID}),
            )
            .await,
            tool(&registry, "search_session_messages", foreign).await,
            tool(&registry, "search_session_messages", malformed.clone()).await,
            // Unconfined operator behavior is unchanged: the API key reads a local session.
            tool(
                &registry,
                "get_session_messages",
                json!({"limit": 0, "session_id": TOOL_ID}),
            )
            .await,
        ];
        // Control: a local session's read meets the probe.
        let control = tool(
            &registry,
            "get_session_messages",
            json!({"session_id": OLDER_ID}),
        )
        .await;
        Ok((actual, control))
    })?;
    assert_eq!(
        actual, expected,
        "machine, cursor and operator answers, with refusals before reader I/O"
    );
    assert!(
        control.get("messages").is_none(),
        "probe control: a local read meets the unreadable transcript, got {control}"
    );
    Ok(())
}

/// The HTTP status and body, then both tools' answers, for one session.
async fn every_read(
    router: &Router,
    registry: &ToolRegistry,
) -> Result<(u16, Value, Value, Value)> {
    let (status, body) = rendered(router, HTTP_ID, "").await?;
    let args = json!({"session_id": HTTP_ID});
    let messages = tool(registry, "get_session_messages", args).await;
    let args = json!({"session_id": HTTP_ID, "query": "Synthetic"});
    let search = tool(registry, "search_session_messages", args).await;
    Ok((status, body, messages, search))
}

/// Without a transcript host there are no shared permits, so every rendered read refuses. The
/// same row, caller and live file answer once a host is bound.
#[test]
fn message_reads_refuse_without_a_transcript_host() -> Result<()> {
    let (bound, unbound) = with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let live = readable(&home, "live.jsonl")?;
        seed_session(&pool, HTTP_ID, 10, &live, TIMESTAMP).await?;
        let pool = Arc::new(pool);
        let read = async |host: Option<TranscriptHost>| -> Result<_> {
            let router = router(services_on(Arc::clone(&pool), &home.0, host.clone()));
            every_read(&router, &tools_on(Arc::clone(&pool), host)?).await
        };
        let host = home.host(&pool);
        Ok((read(Some(host)).await?, read(None).await?))
    })?;
    let (status, _, messages, search) = &bound;
    assert_eq!(
        (
            *status,
            &messages["returned_count"],
            &search["returned_count"]
        ),
        (200, &json!(2), &json!(2)),
        "control"
    );
    let refused = json!({"tool_error": "internal: Transcript reader not available"});
    assert_eq!(
        unbound,
        (
            503,
            json!({"detail": "Transcript reader not available"}),
            refused.clone(),
            refused
        )
    );
    Ok(())
}

/// Every rendered read runs its whole blocking step under the transcript host's shared
/// permits. A closed semaphore refuses each step at once. The unreadable file then gives the
/// same answers, so no read opens the transcript before it holds a permit.
#[test]
fn message_reads_take_the_shared_permit() -> Result<()> {
    let (open, closed, unreadable) = with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let live = readable(&home, "live.jsonl")?;
        seed_session(&pool, HTTP_ID, 10, &live, TIMESTAMP).await?;
        let pool = Arc::new(pool);
        let host = home.host(&pool);
        let router = router(services_on(Arc::clone(&pool), &home.0, host.clone()));
        let registry = tools_on(pool, host.clone())?;
        let read = async || -> Result<(u16, Value, Value)> {
            let (status, _, messages, search) = every_read(&router, &registry).await?;
            Ok((status, messages, search))
        };
        let open = read().await?;
        host.permits().close();
        let closed = read().await?;
        let _read_denial = deny_read(&live)?;
        Ok((open, closed, read().await?))
    })?;
    let summary = |(status, messages, search): &(u16, Value, Value)| {
        (
            *status,
            messages["returned_count"].clone(),
            search["returned_count"].clone(),
        )
    };
    assert_eq!(summary(&open), (200, json!(2), json!(2)), "control");
    assert_eq!(summary(&closed), (500, Value::Null, Value::Null));
    assert_eq!(
        unreadable, closed,
        "a read opened the file without a permit"
    );
    Ok(())
}

/// A transcript outside the transcript folders, named directly or through a linked folder,
/// reads as missing on every surface, so the archive answers when there is one.
#[test]
fn message_reads_take_live_transcripts_only_from_their_folders() -> Result<()> {
    with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let outside = home.0.join("outside");
        fs::create_dir(&outside)?;
        let direct = outside.join("live.jsonl");
        write_lines(&direct, [user_line(0, TIMESTAMP, "Synthetic outside.")])?;
        #[cfg(unix)]
        symlink(&outside, home.transcript("linked"))?;
        let inside = readable(&home, "live.jsonl")?;
        seed_session(&pool, HTTP_ID, 10, &inside, TIMESTAMP).await?;
        let pool = Arc::new(pool);
        let host = home.host(&pool);
        let router = router(services_on(Arc::clone(&pool), &home.0, host.clone()));
        let registry = tools_on(Arc::clone(&pool), host)?;
        let read = async |path: &Path| -> Result<_> {
            let path = path.to_str().expect("fixture path is UTF-8");
            let client = pool.get().await?;
            client
                .execute("UPDATE sessions SET transcript_path = $1", &[&path])
                .await?;
            drop(client);
            let (status, body, messages, search) = every_read(&router, &registry).await?;
            let answers = [body, messages, search];
            let counts = answers
                .each_ref()
                .map(|read| read["returned_count"].clone());
            let archived = answers.map(|read| read.to_string().contains("Synthetic archived."));
            Ok((status, counts, archived))
        };
        let outside_paths = [
            direct,
            #[cfg(unix)]
            home.transcript("linked/live.jsonl"),
        ];
        let every = |count: u64, archived| (200, [(); 3].map(|()| json!(count)), [archived; 3]);
        let control = read(&inside).await?;
        assert_eq!(control, every(2, false));
        for path in &outside_paths {
            assert_eq!(read(path).await?, every(0, false), "{}", path.display());
        }
        let archived = home.0.join("archived.jsonl");
        write_lines(&archived, [user_line(0, TIMESTAMP, "Synthetic archived.")])?;
        archive(&home, HTTP_ID, &archived)?;
        for path in &outside_paths {
            assert_eq!(read(path).await?, every(1, true), "{}", path.display());
        }
        Ok(())
    })
}

/// A doubled owner channel: it records each forwarded read and answers it with the scripted
/// reply, or `OwnerUnavailable` when there is none.
#[derive(Default)]
struct OwnerDouble {
    messages: Mutex<Vec<OwnerMessages>>,
    commits: Mutex<Vec<OwnerCommits>>,
    message_reply: Option<OwnerReply>,
    commits_reply: Option<Value>,
}

impl OwnerDouble {
    fn messages(&self) -> Vec<OwnerMessages> {
        self.messages.lock().expect("forwarded reads").clone()
    }

    fn commits(&self) -> Vec<OwnerCommits> {
        self.commits.lock().expect("forwarded reads").clone()
    }
}

impl OwnerChannel for OwnerDouble {
    fn session_commits(
        &self,
        request: OwnerCommits,
    ) -> BoxFut<'_, Result<Value, OwnerUnavailable>> {
        self.commits.lock().expect("forwarded reads").push(request);
        let reply = self.commits_reply.clone().ok_or(OwnerUnavailable);
        Box::pin(async move { reply })
    }

    fn session_messages(
        &self,
        request: OwnerMessages,
    ) -> BoxFut<'_, Result<OwnerReply, OwnerUnavailable>> {
        self.messages.lock().expect("forwarded reads").push(request);
        let reply = self.message_reply.clone().ok_or(OwnerUnavailable);
        Box::pin(async move { reply })
    }

    fn generate_summary(
        &self,
        _request: OwnerSummary,
    ) -> BoxFut<'_, Result<OwnerReply, OwnerUnavailable>> {
        Box::pin(async { Err(OwnerUnavailable) })
    }
}

/// `services_on` with the fixture's transcript host and an owner channel when one is given.
fn owner_services(pool: Arc<Pool>, home: &FixtureHome, channel: Option<Arc<OwnerDouble>>) -> Host {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(home.host(&pool));
    if let Some(channel) = channel {
        extensions.insert(OwnerChannelPort(channel));
    }
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(SilentPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.0.clone(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    Host(SessionServices::from_context(&context))
}

fn owner_tools(pool: Arc<Pool>, channel: Option<Arc<OwnerDouble>>) -> Result<ToolRegistry> {
    let mut tools = SessionsTools::new(pool, Arc::new(NoTaskReads), Arc::new(NoCheckouts), || {
        Ok(MACHINE.to_string())
    });
    if let Some(channel) = channel {
        tools = tools.with_owner_channel(OwnerChannelPort(channel));
    }
    Ok(ToolRegistry::new(vec![Box::new(tools)])?)
}

fn remote_unavailable(session: &str) -> Result<String> {
    Ok(owner_unavailable_message(
        Uuid::parse_str(session)?,
        Uuid::parse_str(REMOTE)?,
    ))
}

/// Debt B9 (waiver `sessions.http-messages.remote-owner-served`): where Python answers a
/// session another machine owns with 500, the route forwards the read, query included, to
/// the owning machine and relays its status and body. The local transcript is unreadable,
/// so a local read would fail: this machine reads nothing.
#[test]
fn messages_serve_a_remote_owner() -> Result<()> {
    with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let (probe, _read_denial) = unreadable(&home, "remote.jsonl")?;
        seed_owned(&pool, OWNER_ID, 10, REMOTE, &PROJECT.to_string(), &probe).await?;
        let pool = Arc::new(pool);
        let owner_body = json!({"messages": [{"id": "owner-1", "content": "Owner reply."}],
            "total_count": 1, "returned_count": 1, "format": "rendered"});
        let channel = Arc::new(OwnerDouble {
            message_reply: Some(OwnerReply {
                status: 200,
                body: owner_body.clone(),
            }),
            ..OwnerDouble::default()
        });
        let served = router(owner_services(
            Arc::clone(&pool),
            &home,
            Some(Arc::clone(&channel)),
        ));
        assert_eq!(
            rendered(&served, OWNER_ID, "?limit=2&offset=1").await?,
            (200, owner_body),
            "the owner's answer is relayed"
        );
        assert_eq!(
            rendered_as(&served, OWNER_ID, api_key()).await?.0,
            200,
            "a read without a query is forwarded too"
        );
        let (machine_id, session_id) = (Uuid::parse_str(REMOTE)?, Uuid::parse_str(OWNER_ID)?);
        assert_eq!(
            channel.messages(),
            vec![
                OwnerMessages {
                    machine_id,
                    session_id,
                    query: "limit=2&offset=1".into(),
                },
                OwnerMessages {
                    machine_id,
                    session_id,
                    query: String::new(),
                },
            ]
        );
        // The owner's refusal is relayed as it came.
        let refusing = Arc::new(OwnerDouble {
            message_reply: Some(OwnerReply {
                status: 404,
                body: json!({"detail": "Session not found"}),
            }),
            ..OwnerDouble::default()
        });
        let served = router(owner_services(Arc::clone(&pool), &home, Some(refusing)));
        assert_eq!(
            rendered_as(&served, OWNER_ID, api_key()).await?,
            (404, json!({"detail": "Session not found"}))
        );
        Ok(())
    })
}

/// An owner the hub cannot reach, or no owner channel, fails explicitly with 503 before any
/// reader I/O.
#[test]
fn messages_refuse_an_unreachable_owner() -> Result<()> {
    with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let (probe, _read_denial) = unreadable(&home, "remote.jsonl")?;
        seed_owned(&pool, OWNER_ID, 10, REMOTE, &PROJECT.to_string(), &probe).await?;
        let pool = Arc::new(pool);
        let unavailable = (503, json!({"detail": remote_unavailable(OWNER_ID)?}));
        let offline = Arc::new(OwnerDouble::default());
        let served = router(owner_services(
            Arc::clone(&pool),
            &home,
            Some(Arc::clone(&offline)),
        ));
        assert_eq!(
            rendered_as(&served, OWNER_ID, api_key()).await?,
            unavailable,
            "an offline owner fails explicitly"
        );
        assert_eq!(offline.messages().len(), 1, "the owner was asked");
        let unbound = router(owner_services(Arc::clone(&pool), &home, None));
        assert_eq!(
            rendered_as(&unbound, OWNER_ID, api_key()).await?,
            unavailable,
            "no owner channel fails explicitly"
        );
        Ok(())
    })
}

/// Debt B9 (waiver `sessions.mcp-get_session_commits.remote-owner-served`): where Python
/// answers a session another machine owns with an error envelope, the tool forwards the
/// read to the owning machine and answers with the owner's result. No local checkout is
/// read: the fixture has none.
#[test]
fn session_commits_serve_a_remote_owner() -> Result<()> {
    with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let (probe, _read_denial) = unreadable(&home, "remote.jsonl")?;
        seed_owned(&pool, OWNER_ID, 10, REMOTE, &PROJECT.to_string(), &probe).await?;
        let pool = Arc::new(pool);
        let owner_result = json!({"success": true, "session_id": OWNER_ID,
            "commits": [{"hash": "0123456789abcdef0123456789abcdef01234567",
                "message": "Owner commit", "timestamp": TIMESTAMP}],
            "count": 1});
        let channel = Arc::new(OwnerDouble {
            commits_reply: Some(owner_result.clone()),
            ..OwnerDouble::default()
        });
        let registry = owner_tools(Arc::clone(&pool), Some(Arc::clone(&channel)))?;
        let args = json!({"session_id": OWNER_ID, "max_commits": 5});
        assert_eq!(
            tool(&registry, "get_session_commits", args).await,
            owner_result,
            "the owner's result is relayed"
        );
        assert_eq!(
            channel.commits(),
            vec![OwnerCommits {
                machine_id: Uuid::parse_str(REMOTE)?,
                session_id: Uuid::parse_str(OWNER_ID)?,
                max_commits: 5,
            }]
        );
        Ok(())
    })
}

/// An owner the hub cannot reach, or no owner channel, is the tool's explicit failure.
#[test]
fn session_commits_refuse_an_unreachable_owner() -> Result<()> {
    with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let (probe, _read_denial) = unreadable(&home, "remote.jsonl")?;
        seed_owned(&pool, OWNER_ID, 10, REMOTE, &PROJECT.to_string(), &probe).await?;
        let pool = Arc::new(pool);
        let unavailable = json!({"success": false, "error": remote_unavailable(OWNER_ID)?});
        let offline = Arc::new(OwnerDouble::default());
        let registry = owner_tools(Arc::clone(&pool), Some(Arc::clone(&offline)))?;
        let args = json!({"session_id": OWNER_ID});
        assert_eq!(
            tool(&registry, "get_session_commits", args.clone()).await,
            unavailable,
            "an offline owner fails explicitly"
        );
        assert_eq!(
            offline.commits(),
            vec![OwnerCommits {
                machine_id: Uuid::parse_str(REMOTE)?,
                session_id: Uuid::parse_str(OWNER_ID)?,
                max_commits: 20,
            }],
            "the owner was asked, with the tool's default page"
        );
        let unbound = owner_tools(Arc::clone(&pool), None)?;
        assert_eq!(
            tool(&unbound, "get_session_commits", args).await,
            unavailable,
            "no owner channel fails explicitly"
        );
        Ok(())
    })
}

/// The caller's project is the authority the owner would be asked under. A remote row in
/// another project, however it is named, is refused here and never reaches the owner.
#[test]
fn session_commits_refuse_a_foreign_project_owner() -> Result<()> {
    with_session("active", async |pool| {
        let home = FixtureHome::new()?;
        let (probe, _read_denial) = unreadable(&home, "foreign-remote.jsonl")?;
        seed_owned(
            &pool,
            FOREIGN_REMOTE_ID,
            11,
            REMOTE,
            FOREIGN_PROJECT,
            &probe,
        )
        .await?;
        let pool = Arc::new(pool);
        let channel = Arc::new(OwnerDouble {
            commits_reply: Some(json!({"success": true, "commits": [], "count": 0})),
            ..OwnerDouble::default()
        });
        let registry = owner_tools(Arc::clone(&pool), Some(Arc::clone(&channel)))?;
        // The canonical id, a unique id prefix, and the project-qualified number.
        for reference in [
            FOREIGN_REMOTE_ID,
            &FOREIGN_REMOTE_ID[..30],
            "synthetic-foreign#11",
        ] {
            assert_eq!(
                tool(
                    &registry,
                    "get_session_commits",
                    json!({"session_id": reference})
                )
                .await,
                json!({"success": false, "error": format!("Session {reference} not found")}),
                "{reference} is outside the caller's project"
            );
        }
        assert!(channel.commits().is_empty(), "the owner was never asked");
        Ok(())
    })
}
