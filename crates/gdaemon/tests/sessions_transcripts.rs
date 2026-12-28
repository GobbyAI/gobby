//! Sessions transcript contracts over synthetic rows and isolated files.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Cursor};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::http::HeaderMap;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::files_home::held_folder::HeldFolder;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::compare::CompareLog;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_sessions::transcript_restore::{
    PublishOps, RestoreError, StdPublishOps, restore_transcript,
};
use gobby_sessions::transcript_service::{
    TranscriptHost, TranscriptReaderError, get_rendered_messages,
};
use gobby_sessions::transcripts::gzip_seek::write_blocked_gzip;
use gobby_sessions::transcripts::paths::{
    DiscoveryContext, DiscoveryOptions, TranscriptFolders, find_transcript_on_disk,
};
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::BodyExt;
use hyper::Request;
use serde_json::{Value, json};
use uuid::Uuid;

const WINDOW_CORPUS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/sessions_transcripts/cases/window.json"
));
const RECORDINGS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/contracts/v3");
const USER: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000001);
const MACHINE: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000002);
const PROJECT: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000003);
const SESSION: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000004);
const REMOTE_MACHINE: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000005);
const REMOTE_SESSION: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000006);
const MISSING_SESSION: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000007);

struct FixtureKey;

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: USER.to_string(),
                machine_id: MACHINE.to_string(),
                key_id: "71000000-0000-4000-8000-000000000008".into(),
            }))
        })
    }
}

fn front_door(home: &Path, pool: Arc<Pool>, backend: RouteBackend) -> Result<FrontDoor> {
    front_door_to(home, pool, backend, "127.0.0.1:9".parse()?, None)
}

fn front_door_to(
    home: &Path,
    pool: Arc<Pool>,
    backend: RouteBackend,
    target: SocketAddr,
    compare_log: Option<Arc<CompareLog>>,
) -> Result<FrontDoor> {
    front_door_over(&home.join("work"), home, pool, backend, target, compare_log)
}

/// A door whose configured Claude transcript folder is `transcripts`.
fn front_door_over(
    transcripts: &Path,
    home: &Path,
    pool: Arc<Pool>,
    backend: RouteBackend,
    target: SocketAddr,
    compare_log: Option<Arc<CompareLog>>,
) -> Result<FrontDoor> {
    let auth = AuthState::new(
        "transcript-fixture-proof".into(),
        Some(Arc::new(FixtureKey)),
        home.join("bootstrap.yaml"),
    )?;
    let mut state = FrontDoorState::new(target, BackendState::Down, Arc::new(auth))
        .with_credential_home(home.to_path_buf());
    state.compare_log = compare_log;
    let mut config = ConfigEpoch::unpublished();
    Arc::make_mut(&mut config.active_values).insert(
        "session_lifecycle.claude_transcript_dir".into(),
        json!(transcripts),
    );
    let (config_publisher, config) = config_channel(config);
    let mut extensions = Extensions::new();
    extensions.insert(TranscriptHost::new(Arc::clone(&pool), home.to_path_buf()));
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }));
    let table = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([("sessions".into(), backend)]),
        &state,
    );
    Ok(FrontDoor::new(state, table))
}

fn local_tools(home: &Path, pool: &Arc<Pool>) -> Result<ToolRegistry> {
    let host = Arc::new(TranscriptHost::new(Arc::clone(pool), home.to_path_buf()));
    Ok(ToolRegistry::new(vec![Box::new(
        gobby_daemon::front_door::sessions::tools(pool).with_transcripts(host),
    )])?)
}

fn operator() -> ToolContext {
    ToolContext {
        project_id: Some(PROJECT.to_string()),
        machine_id: Some(MACHINE.to_string()),
        caller: Some(ToolCaller::ApiKey {
            user_id: USER.to_string(),
        }),
        ..ToolContext::default()
    }
}

async fn request(
    door: &FrontDoor,
    method: &str,
    session: Uuid,
    suffix: &str,
) -> Result<(u16, Vec<u8>)> {
    let (status, _, body) = request_with_range(door, method, session, suffix, None).await?;
    Ok((status, body))
}

async fn request_with_range(
    door: &FrontDoor,
    method: &str,
    session: Uuid,
    suffix: &str,
    range: Option<&str>,
) -> Result<(u16, HeaderMap, Vec<u8>)> {
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("/api/sessions/{session}/{suffix}"))
        .header("host", "localhost")
        .header(
            "authorization",
            "Bearer gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP",
        );
    if let Some(range) = range {
        builder = builder.header("range", range);
    }
    let request = builder.body(Body::empty())?;
    let response = door.handle(request, "127.0.0.1:4000".parse()?, false).await;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await?.to_bytes().to_vec();
    Ok((status, headers, bytes))
}

fn recording(name: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(format!(
        "{RECORDINGS}/{name}.json"
    ))?)?)
}

fn small_transcript() -> Result<String> {
    let recorded = recording("sessions_http_transcript")?;
    Ok(recorded["response"]["body"]
        .as_str()
        .context("recorded transcript")?
        .to_owned())
}

fn response_json(response: (u16, Vec<u8>)) -> Result<(u16, Value)> {
    Ok((
        response.0,
        serde_json::from_slice(&response.1)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&response.1))),
    ))
}

#[test]
fn status_transports_match_python() -> Result<()> {
    let text = small_transcript()?;
    let (http, tool, archived) = row_fixture(&text, async |home, pool, primary, _| {
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let http = response_json(request(&door, "GET", SESSION, "transcript/status").await?)?;
        let tool = local_tools(home, &pool)?
            .call(
                "gobby-sessions",
                "get_transcript_status",
                operator(),
                json!({"session_id": SESSION}),
            )
            .await
            .map_err(|error| error.to_string());
        let archive = home.join("session_transcripts");
        fs::create_dir_all(&archive)?;
        let archive_path = archive.join("synthetic-session.jsonl.gz");
        write_blocked_gzip(&mut Cursor::new(fs::read(primary)?), &archive_path, 65536)?;
        let archived = local_tools(home, &pool)?
            .call(
                "gobby-sessions",
                "get_transcript_status",
                operator(),
                json!({"session_id": SESSION}),
            )
            .await
            .map_err(|error| error.to_string());
        Ok((http, tool, (archived, archive_path)))
    })?;
    let mut expected_http =
        recording("sessions_http_transcript_status")?["response"]["body"].clone();
    expected_http["session_id"] = json!(SESSION);
    let mut expected_tool =
        recording("sessions_mcp_transcript_status")?["response"]["result"].clone();
    expected_tool["session_id"] = json!(SESSION);
    assert_eq!((http, tool), ((200, expected_http), Ok(expected_tool)));
    let archived_reply = archived.0.map_err(anyhow::Error::msg)?;
    assert_eq!(archived_reply["archive_path"], json!(archived.1));
    Ok(())
}

#[test]
fn raw_transcripts_preserve_stream_contract() -> Result<()> {
    let text = small_transcript()?;
    let (live, partial, archived) = row_fixture(&text, async |home, pool, primary, _| {
        let door = front_door(home, pool, RouteBackend::Native)?;
        let live = request_with_range(&door, "GET", SESSION, "transcript", None).await?;
        let partial =
            request_with_range(&door, "GET", SESSION, "transcript", Some("bytes=0-9")).await?;
        let archive = home.join("session_transcripts");
        fs::create_dir_all(&archive)?;
        write_blocked_gzip(
            &mut Cursor::new(fs::read(primary)?),
            &archive.join("synthetic-session.jsonl.gz"),
            65536,
        )?;
        fs::remove_file(primary)?;
        let archived = request_with_range(&door, "GET", SESSION, "transcript", None).await?;
        Ok((live, partial, archived))
    })?;
    let attachment = format!("attachment; filename=\"{SESSION}.jsonl\"");
    assert_eq!(live.0, 200);
    assert_eq!(live.1["content-type"], "application/x-ndjson");
    assert_eq!(live.1["content-disposition"], attachment.as_str());
    assert_eq!(live.2, text.as_bytes());
    assert_eq!(partial.0, 206);
    assert_eq!(
        partial.1["content-range"],
        format!("bytes 0-9/{}", text.len()).as_str()
    );
    assert_eq!(partial.2, &text.as_bytes()[..10]);
    assert_eq!(archived.0, 200);
    assert_eq!(archived.1["content-type"], "application/x-ndjson");
    assert_eq!(archived.1["content-disposition"], attachment.as_str());
    assert_eq!(archived.2, text.as_bytes());
    Ok(())
}

/// `source=archive` skips a present live file, marks its answer as the archive, and keeps
/// the owner checks. Only that selector carries the marker, so a route that ignores the
/// query cannot pass a live file off as the archive.
#[test]
fn archive_only_download_skips_the_live_file_and_marks_its_answer() -> Result<()> {
    let text = small_transcript()?;
    let archived_text = format!("{text}{{\"type\":\"archived-only\"}}\n");
    let answers = row_fixture(&text, async |home, pool, _, _| {
        let door = front_door(home, pool, RouteBackend::Native)?;
        let selected = "transcript?source=archive";
        let without_archive = request_with_range(&door, "GET", SESSION, selected, None).await?;
        archive_text(home, &archived_text)?;
        let archive = request_with_range(&door, "GET", SESSION, selected, None).await?;
        let live = request_with_range(&door, "GET", SESSION, "transcript", None).await?;
        let unknown = request(&door, "GET", SESSION, "transcript?source=live").await?;
        let remote = request(&door, "GET", REMOTE_SESSION, selected).await?;
        let missing = request(&door, "GET", MISSING_SESSION, selected).await?;
        Ok((without_archive, archive, live, unknown, remote, missing))
    })?;
    let (without_archive, archive, live, unknown, remote, missing) = answers;
    let marker = "x-gobby-transcript-source";
    assert_eq!(
        response_json((without_archive.0, without_archive.2))?,
        (404, json!({"detail": "No transcript archive found"}))
    );
    assert!(without_archive.1.get(marker).is_none());
    assert_eq!(archive.0, 200);
    assert_eq!(archive.1[marker], "archive");
    assert_eq!(archive.1["content-type"], "application/x-ndjson");
    assert_eq!(archive.2, archived_text.as_bytes());
    assert_eq!((live.0, live.2.as_slice()), (200, text.as_bytes()));
    assert!(
        live.1.get(marker).is_none(),
        "the default answer is unmarked"
    );
    assert_eq!(
        response_json(unknown)?,
        (422, json!({"detail": "Invalid transcript source"}))
    );
    assert_eq!(
        response_json(remote)?,
        (403, json!({"detail": "Session belongs to another machine"}))
    );
    assert_eq!(
        response_json(missing)?,
        (404, json!({"detail": "Session not found"}))
    );
    Ok(())
}

/// A filesystem without a no-replace rename.
struct NoRename {
    copy_fails: bool,
}

impl PublishOps for NoRename {
    fn rename_new(
        &self,
        _folder: &HeldFolder,
        _staged: &OsStr,
        _destination: &OsStr,
    ) -> io::Result<()> {
        #[cfg(unix)]
        return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
        #[cfg(not(unix))]
        Err(io::ErrorKind::Unsupported.into())
    }

    fn copy_new(
        &self,
        folder: &HeldFolder,
        staged: &OsStr,
        destination: &OsStr,
    ) -> io::Result<u64> {
        if self.copy_fails {
            return Err(io::Error::other("fixture copy failure"));
        }
        StdPublishOps.copy_new(folder, staged, destination)
    }
}

#[test]
fn restore_preserves_file_and_row_contracts() -> Result<()> {
    let text = small_transcript()?;
    let temp = tempfile::tempdir()?;
    let archive = temp.path().join("archive.jsonl.gz");
    let destination = temp.path().join("restored.jsonl");
    let missing = restore_transcript(&archive, &destination, &StdPublishOps);
    write_blocked_gzip(&mut Cursor::new(text.as_bytes()), &archive, 65536)?;
    let published = restore_transcript(&archive, &destination, &StdPublishOps);
    let published_bytes = fs::read(&destination).ok();
    let conflict = restore_transcript(&archive, &destination, &StdPublishOps);
    let retained_bytes = fs::read(&destination).ok();
    let corrupt_archive = temp.path().join("corrupt.jsonl.gz");
    let corrupt_destination = temp.path().join("corrupt-restored.jsonl");
    fs::write(&corrupt_archive, b"not a gzip stream")?;
    let corrupt = restore_transcript(&corrupt_archive, &corrupt_destination, &StdPublishOps);
    let fallback_destination = temp.path().join("fallback.jsonl");
    let fallback_ops = NoRename { copy_fails: false };
    let fallback = restore_transcript(&archive, &fallback_destination, &fallback_ops);
    let fallback_bytes = fs::read(&fallback_destination).ok();
    let fallback_conflict = restore_transcript(&archive, &fallback_destination, &fallback_ops);
    let fallback_retained = fs::read(&fallback_destination).ok();
    let failed_destination = temp.path().join("copy-failed.jsonl");
    let copy_failure = restore_transcript(
        &archive,
        &failed_destination,
        &NoRename { copy_fails: true },
    );
    let expected =
        recording("sessions_http_restore_transcript_no_file")?["response"]["body"].clone();
    let (response, file, restored, restored_file, path) =
        row_fixture(&text, async |home, pool, primary, _| {
            let door = front_door(home, pool, RouteBackend::Native)?;
            let response =
                response_json(request(&door, "POST", SESSION, "restore-transcript").await?)?;
            let file = fs::read(primary)?;
            let archive = home.join("session_transcripts");
            fs::create_dir_all(&archive)?;
            write_blocked_gzip(
                &mut Cursor::new(&file),
                &archive.join("synthetic-session.jsonl.gz"),
                65536,
            )?;
            fs::remove_file(primary)?;
            let restored =
                response_json(request(&door, "POST", SESSION, "restore-transcript").await?)?;
            let restored_file = fs::read(primary).ok();
            Ok((
                response,
                file,
                restored,
                restored_file,
                primary.to_path_buf(),
            ))
        })?;
    let (fault, published_after_fault, before, after, archive_unchanged, entries, second) =
        row_fixture(&text, async |home, pool, primary, url| {
            let archive = home.join("session_transcripts");
            fs::create_dir_all(&archive)?;
            let archive_path = archive.join("synthetic-session.jsonl.gz");
            write_blocked_gzip(&mut Cursor::new(fs::read(primary)?), &archive_path, 65536)?;
            let archive_before = fs::read(&archive_path)?;
            fs::remove_file(primary)?;
            let client = pool.get().await?;
            client.execute("UPDATE sessions SET transcript_processed = TRUE, transcript_processing_failure_count = 2 WHERE id = $1", &[&SESSION]).await?;
            let before: Value = client
                .query_one(
                    "SELECT to_jsonb(sessions) FROM sessions WHERE id = $1",
                    &[&SESSION],
                )
                .await?
                .get(0);
            drop(client);
            // The run role may not create objects in the fixture schema, so the reset
            // fault is a pool whose transactions default to read-only: the row read
            // succeeds and the processing reset's UPDATE is refused.
            let separator = if url.contains('?') { '&' } else { '?' };
            let read_only = Arc::new(Pool::build(
                &format!("{url}{separator}options=-cdefault_transaction_read_only%3Don"),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-sessions-transcripts-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            let door = front_door(home, read_only, RouteBackend::Native)?;
            let fault =
                response_json(request(&door, "POST", SESSION, "restore-transcript").await?)?;
            let published = fs::read(primary).ok();
            let after: Value = pool
                .get()
                .await?
                .query_one(
                    "SELECT to_jsonb(sessions) FROM sessions WHERE id = $1",
                    &[&SESSION],
                )
                .await?
                .get(0);
            let entries = fs::read_dir(primary.parent().context("fixture destination parent")?)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            let second =
                response_json(request(&door, "POST", SESSION, "restore-transcript").await?)?;
            Ok((
                fault,
                published,
                before,
                after,
                fs::read(&archive_path)? == archive_before,
                entries,
                second,
            ))
        })?;
    assert_eq!(
        (response, file),
        ((404, expected.clone()), text.as_bytes().to_vec())
    );
    assert_eq!(
        restored,
        (
            200,
            json!({"status":"restored", "session_id":SESSION, "path":path, "size":text.len()})
        )
    );
    assert_eq!(restored_file.as_deref(), Some(text.as_bytes()));
    assert_eq!(fault, (500, json!({"detail":"Internal server error"})));
    assert_eq!(published_after_fault.as_deref(), Some(text.as_bytes()));
    assert_eq!(before, after);
    assert!(archive_unchanged);
    assert_eq!(entries, [std::ffi::OsString::from("long.jsonl")]);
    assert_eq!(second, (404, expected.clone()));
    assert!(
        matches!(missing, Err(RestoreError::ArchiveMissing)),
        "{missing:?}"
    );
    assert_eq!(published?.bytes, text.len() as u64);
    assert_eq!(published_bytes.as_deref(), Some(text.as_bytes()));
    assert!(
        matches!(conflict, Err(RestoreError::DestinationExists)),
        "{conflict:?}"
    );
    assert_eq!(retained_bytes, published_bytes);
    assert!(
        matches!(corrupt, Err(RestoreError::CorruptArchive)),
        "{corrupt:?}"
    );
    assert!(!corrupt_destination.exists());
    assert_eq!(fallback?.bytes, text.len() as u64);
    assert_eq!(fallback_bytes.as_deref(), Some(text.as_bytes()));
    assert!(
        matches!(fallback_conflict, Err(RestoreError::DestinationExists)),
        "{fallback_conflict:?}"
    );
    assert_eq!(fallback_retained, fallback_bytes);
    assert!(
        matches!(copy_failure, Err(RestoreError::Io(_))),
        "{copy_failure:?}"
    );
    assert!(!failed_destination.exists());
    Ok(())
}

#[test]
fn transcript_surfaces_are_dormant_and_scoped() -> Result<()> {
    let text = small_transcript()?;
    let (native, proxy, compare, metadata, bytes) =
        row_fixture(&text, async |home, pool, primary, _| {
            let native = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
            let proxy = front_door(home, Arc::clone(&pool), RouteBackend::Proxy)?;
            let compare = front_door(home, Arc::clone(&pool), RouteBackend::Compare)?;
            let native = request(&native, "GET", SESSION, "transcript/status")
                .await?
                .0;
            let proxy = request(&proxy, "GET", SESSION, "transcript/status")
                .await?
                .0;
            let compare = request(&compare, "GET", SESSION, "transcript/status")
                .await?
                .0;
            let registry = local_tools(home, &pool)?;
            let metadata = ["get_transcript_status", "restore_session_transcript"].map(|name| {
                registry
                    .tool("gobby-sessions", name)
                    .map(|tool| tool.read_only())
            });
            Ok((native, proxy, compare, metadata, fs::read(primary)?))
        })?;
    assert_eq!(
        (native, proxy, compare, metadata),
        (200, 503, 503, [Some(true), Some(false)])
    );
    assert_eq!(bytes, text.as_bytes());
    Ok(())
}

#[test]
fn admission_and_owner_fail_before_io() -> Result<()> {
    let text = small_transcript()?;
    let case = window_fixture()?;
    let (actual, expected, local, discovered) =
        row_fixture(&text, async |home, pool, primary, _| {
            let root = primary.parent().context("fixture root")?.to_path_buf();
            let archive = home.join("session_transcripts");
            let roots = TranscriptRoots {
                transcript_roots: &[root],
                archive_dir: &archive,
            };
            let mut actual = Vec::new();
            let mut expected = Vec::new();
            for row in case["expect"]["answers"]
                .as_array()
                .context("reader answers")?
            {
                let query = &row["query"];
                let Some(reference) = query["session_id"].as_str() else {
                    continue;
                };
                let (id, outcome) = match reference {
                    "synthetic-missing" => {
                        assert_eq!(row["answer"]["returned"], 0);
                        assert!(
                            row["answer"]["first_id"].is_null()
                                && row["answer"]["last_id"].is_null()
                        );
                        (MISSING_SESSION, TranscriptReaderError::SessionNotFound)
                    }
                    "synthetic-remote" => {
                        assert_eq!(row["answer"]["error"], "RemoteSessionOwnershipError");
                        (REMOTE_SESSION, TranscriptReaderError::ForeignMachine)
                    }
                    _ => anyhow::bail!("unexpected reader reference {reference}"),
                };
                let result = get_rendered_messages(
                    &pool,
                    &roots,
                    MACHINE,
                    id,
                    query["limit"].as_i64(),
                    query["offset"].as_i64().unwrap_or(0),
                )
                .await
                .map(|messages| messages.len());
                actual.push((reference.to_owned(), result));
                expected.push((reference.to_owned(), Err(outcome)));
            }
            let local = get_rendered_messages(&pool, &roots, MACHINE, SESSION, Some(5), 0)
                .await
                .map(|messages| messages.len());
            let discovery_path = home.join(".claude/projects/fixture/synthetic-session.jsonl");
            fs::create_dir_all(discovery_path.parent().context("discovery root")?)?;
            fs::copy(primary, &discovery_path)?;
            let discovered = find_transcript_on_disk(
                &TranscriptFolders::new(home, None),
                "claude",
                "synthetic-session",
                DiscoveryOptions {
                    context: DiscoveryContext::Recovery,
                    cwd: None,
                    max_age_days: 90,
                },
            )?;
            Ok((actual, expected, local, (discovered, discovery_path)))
        })?;
    assert_eq!(actual.len(), 2);
    assert_eq!(actual, expected);
    assert_eq!(local, Ok(2));
    assert_eq!(discovered.0, Some(discovered.1));
    Ok(())
}

#[test]
fn rendered_messages_http_clamps_large_limit_and_preserves_continuation() -> Result<()> {
    let text: String = (0..=200)
        .map(|index| {
            let line = json!({
                "type": "user",
                "uuid": format!("synthetic-{index}"),
                "timestamp": "2026-01-01T00:00:00Z",
                "message": {"role": "user", "content": format!("Group {index}")}
            });
            format!("{line}\n")
        })
        .collect();

    let ((first_status, first), (last_status, last)) =
        row_fixture(&text, async |home, pool, _, _| {
            let door = front_door(home, pool, RouteBackend::Native)?;
            let first = request(&door, "GET", SESSION, "messages?limit=10000").await?;
            let last = request(&door, "GET", SESSION, "messages?limit=10000&offset=200").await?;
            Ok((response_json(first)?, response_json(last)?))
        })?;

    assert_eq!(first_status, 200, "{first}");
    assert_eq!(first["rendered_count"], 201);
    assert_eq!(first["returned_count"], 200);
    assert_eq!(first["degraded"], false);
    let groups = first["messages"].as_array().context("first-page groups")?;
    assert_eq!(groups.len(), 200);
    assert_eq!(groups[0]["content"], "Group 0");
    assert_eq!(groups[199]["content"], "Group 199");

    assert_eq!(last_status, 200, "{last}");
    assert_eq!(last["rendered_count"], 201);
    assert_eq!(last["returned_count"], 1);
    let groups = last["messages"].as_array().context("last-page groups")?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["content"], "Group 200");
    Ok(())
}

fn window_fixture() -> Result<Value> {
    let corpus: Value = serde_json::from_str(WINDOW_CORPUS)?;
    corpus["cases"]
        .as_array()
        .context("window cases")?
        .iter()
        .find(|case| case["id"] == "window_reader_limit_clamp")
        .cloned()
        .context("reader clamp case")
}

fn row_fixture<T>(
    text: &str,
    test: impl AsyncFnOnce(&Path, Arc<Pool>, &Path, &str) -> Result<T>,
) -> Result<T> {
    let home = tempfile::tempdir()?;
    let root = home.path().join("work");
    fs::create_dir(&root)?;
    let primary = root.join("long.jsonl");
    fs::write(&primary, text)?;
    fs::write(home.path().join("machine_id"), MACHINE.to_string())?;

    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = super::fixture_database::migrated_database(&guard)?;
    {
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'transcript@example.test', 'Synthetic', 'synthetic')",
            &[&USER],
        )?;
        client.execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'transcript-test', $2)",
            &[&MACHINE, &USER],
        )?;
        client.execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'transcript-test-remote', $2)",
            &[&REMOTE_MACHINE, &USER],
        )?;
        client.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'transcript-test')",
            &[&PROJECT],
        )?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, transcript_path) VALUES ($1, 'synthetic-session', $2, 'claude', $3, 1, 'active', $4)",
            &[&SESSION, &MACHINE, &PROJECT, &primary.to_str().context("fixture path")?],
        )?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, transcript_path) VALUES ($1, 'synthetic-remote', $2, 'claude', $3, 2, 'active', $4)",
            &[&REMOTE_SESSION, &REMOTE_MACHINE, &PROJECT, &root.join("unavailable.jsonl").to_str().context("fixture path")?],
        )?;
    }
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-transcripts-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(test(home.path(), pool, &primary, database.url()));
    database.teardown()?;
    result
}

#[test]
fn row_backed_reader_clamps_rendered_windows() -> Result<()> {
    let case = window_fixture()?;
    let text = case["files"][0]["text"].as_str().context("fixture text")?;
    let (actual, expected) = row_fixture(text, async |home, pool, primary, _| {
        let archive = home.join("session_transcripts");
        let roots = TranscriptRoots {
            transcript_roots: &[primary.parent().context("fixture root")?.to_path_buf()],
            archive_dir: &archive,
        };
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for row in case["expect"]["answers"]
            .as_array()
            .context("reader answers")?
        {
            let query = &row["query"];
            if query.get("session_id").is_some() {
                continue;
            }
            let result = get_rendered_messages(
                &pool,
                &roots,
                MACHINE,
                SESSION,
                query["limit"].as_i64(),
                query["offset"].as_i64().unwrap_or(0),
            )
            .await;
            let normalized = result.map(|messages| {
                let prefix = SESSION.to_string();
                let normalize = |id: &str| id.replacen(&prefix, "synthetic-session", 1);
                json!({
                    "returned": messages.len(),
                    "first_id": messages.first().map(|message| normalize(&message.id)),
                    "last_id": messages.last().map(|message| normalize(&message.id)),
                })
            });
            actual.push((query.clone(), normalized));
            expected.push((
                query.clone(),
                Ok::<_, TranscriptReaderError>(row["answer"].clone()),
            ));
        }
        Ok::<_, anyhow::Error>((actual, expected))
    })?;
    assert_eq!(actual.len(), 9);
    assert_eq!(actual, expected);
    Ok(())
}

/// Name the fixture session's source outside the CLIs whose transcripts are searched for on
/// disk, so a status read never looks under this user's real home directory. The blocking
/// client needs a thread outside the test's runtime.
fn without_disk_discovery(url: &str) -> Result<()> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<()> {
                connect_readwrite_without_grant(url)?.execute(
                    "UPDATE sessions SET source = 'fixture' WHERE id = $1",
                    &[&SESSION],
                )?;
                Ok(())
            })
            .join()
            .expect("the source update thread")
    })
}

#[cfg(unix)]
async fn rendered_ids(pool: &Pool, root: &Path, archives: &Path) -> Result<Vec<String>> {
    let roots = TranscriptRoots {
        transcript_roots: &[root.to_path_buf()],
        archive_dir: archives,
    };
    let messages = get_rendered_messages(pool, &roots, MACHINE, SESSION, None, 0)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    Ok(messages.into_iter().map(|message| message.id).collect())
}

/// Operator ruling, 2026-12-11: a final symbolic link is not a regular transcript file, so
/// status and rendering use the archive, as the raw download does. Python follows the link.
#[cfg(unix)]
#[test]
fn a_linked_live_transcript_falls_through_to_the_archive() -> Result<()> {
    let text = small_transcript()?;
    let (before, status, rendered) = row_fixture(&text, async |home, pool, primary, url| {
        without_disk_discovery(url)?;
        let root = primary.parent().context("fixture root")?;
        let archives = home.join("session_transcripts");
        let before = rendered_ids(&pool, root, &archives).await?;
        fs::create_dir_all(&archives)?;
        write_blocked_gzip(
            &mut Cursor::new(text.as_bytes()),
            &archives.join("synthetic-session.jsonl.gz"),
            65536,
        )?;
        let empty = root.join("empty.jsonl");
        fs::write(&empty, "")?;
        fs::remove_file(primary)?;
        std::os::unix::fs::symlink(&empty, primary)?;

        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let (_, status) =
            response_json(request(&door, "GET", SESSION, "transcript/status").await?)?;
        let rendered = rendered_ids(&pool, root, &archives).await?;
        Ok((before, status, rendered))
    })?;
    assert!(!before.is_empty(), "the fixture must render messages");
    assert_eq!(
        (
            &status["live_exists"],
            &status["availability"],
            &status["parsed_message_count"],
            rendered,
        ),
        (&json!(false), &json!("archive_only"), &json!(2), before)
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_linked_archive_counts_as_missing() -> Result<()> {
    let text = small_transcript()?;
    let (tool, status, rendered, still_linked) =
        row_fixture(&text, async |home, pool, primary, url| {
            without_disk_discovery(url)?;
            let root = primary.parent().context("fixture root")?;
            let archives = home.join("session_transcripts");
            fs::create_dir_all(&archives)?;
            let target = home.join("elsewhere.jsonl.gz");
            write_blocked_gzip(&mut Cursor::new(text.as_bytes()), &target, 65536)?;
            let linked = archives.join("synthetic-session.jsonl.gz");
            std::os::unix::fs::symlink(&target, &linked)?;
            fs::remove_file(primary)?;

            let tool = local_tools(home, &pool)?
                .call(
                    "gobby-sessions",
                    "get_transcript_status",
                    operator(),
                    json!({"session_id": SESSION}),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
            let (_, status) =
                response_json(request(&door, "GET", SESSION, "transcript/status").await?)?;
            let rendered = rendered_ids(&pool, root, &archives).await?;
            let still_linked = fs::symlink_metadata(&linked)?.is_symlink();
            Ok((tool, status, rendered, still_linked))
        })?;
    assert_eq!(
        (
            &tool["exists"],
            &status["archive_exists"],
            &status["availability"],
            rendered,
            still_linked,
        ),
        (
            &json!(false),
            &json!(false),
            &json!("missing"),
            Vec::<String>::new(),
            true
        )
    );
    Ok(())
}

/// Compare runs the native status read beside Python's, so counting an archive that has no
/// seek index must not rewrite the archive or publish an index.
#[test]
fn archive_status_without_a_seek_index_writes_nothing() -> Result<()> {
    let text = small_transcript()?;
    let (status, before, after) = row_fixture(&text, async |home, pool, primary, url| {
        without_disk_discovery(url)?;
        let archives = home.join("session_transcripts");
        fs::create_dir_all(&archives)?;
        let archive = archives.join("synthetic-session.jsonl.gz");
        write_blocked_gzip(&mut Cursor::new(text.as_bytes()), &archive, 65536)?;
        fs::remove_file(archives.join("synthetic-session.jsonl.gz.gobby-gzip-index.json"))?;
        fs::remove_file(primary)?;

        let files = || -> Result<Vec<_>> {
            let mut files = Vec::new();
            for entry in fs::read_dir(&archives)? {
                let entry = entry?;
                let metadata = entry.metadata()?;
                files.push((entry.file_name(), metadata.len(), metadata.modified()?));
            }
            files.sort();
            Ok(files)
        };
        let before = files()?;
        let door = front_door(home, pool, RouteBackend::Native)?;
        let (_, status) =
            response_json(request(&door, "GET", SESSION, "transcript/status").await?)?;
        Ok((status, before, files()?))
    })?;
    assert_eq!(
        (
            &status["availability"],
            &status["content_state"],
            &status["raw_record_count"],
            &status["parsed_message_count"],
        ),
        (
            &json!("archive_only"),
            &json!("messages"),
            &json!(2),
            &json!(2)
        )
    );
    assert_eq!(after, before);
    Ok(())
}

/// Under Compare the native leg answers beside Python's. The stub backend gives the expected
/// status, so a logged match with a native 200 shows that the native leg counted the archive.
#[cfg(unix)]
#[test]
fn compare_archive_status_matches_and_writes_nothing() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    use axum::http::header::CONTENT_TYPE;
    use gobby_daemon::front_door::compare::{Outcome, Record, log_path};

    let text = small_transcript()?;
    let expected = json!({
        "session_id": SESSION.to_string(),
        "live_exists": false,
        "archive_exists": true,
        "availability": "archive_only",
        "content_state": "messages",
        "session_source": "fixture",
        "detected_source": "claude",
        "source_mismatch": true,
        "raw_record_count": 2,
        "parsed_message_count": 2,
    });
    let python = expected.to_string();
    let (answer, log, before, after) = row_fixture(&text, async |home, pool, primary, url| {
        without_disk_discovery(url)?;
        let archives = home.join("session_transcripts");
        fs::create_dir_all(&archives)?;
        let archive = archives.join("synthetic-session.jsonl.gz");
        write_blocked_gzip(&mut Cursor::new(text.as_bytes()), &archive, 65536)?;
        fs::remove_file(archives.join("synthetic-session.jsonl.gz.gobby-gzip-index.json"))?;
        fs::remove_file(primary)?;
        // A mode that no archive writer picks, so a rewritten archive cannot keep it by chance.
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o640))?;

        let files = || -> Result<Vec<_>> {
            let mut files = Vec::new();
            for entry in fs::read_dir(&archives)? {
                let entry = entry?;
                let metadata = entry.metadata()?;
                files.push((
                    entry.file_name(),
                    metadata.permissions().mode() & 0o777,
                    metadata.modified()?,
                    fs::read(entry.path())?,
                ));
            }
            files.sort();
            Ok(files)
        };
        let before = files()?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let target = listener.local_addr()?;
        let stub = axum::Router::new().fallback(move || {
            let body = python.clone();
            async move { ([(CONTENT_TYPE, "application/json")], body) }
        });
        tokio::spawn(async move { axum::serve(listener, stub).await });
        let log = Arc::new(CompareLog::open(home)?);
        let door = front_door_to(home, pool, RouteBackend::Compare, target, Some(log))?;
        let answer = response_json(request(&door, "GET", SESSION, "transcript/status").await?)?;
        Ok((
            answer,
            fs::read_to_string(log_path(home))?,
            before,
            files()?,
        ))
    })?;
    assert_eq!(answer, (200, expected));
    let records = log
        .lines()
        .map(serde_json::from_str::<Record>)
        .collect::<Result<Vec<_>, _>>()?;
    let legs: Vec<_> = records
        .iter()
        .map(|record| (record.outcome, record.native_status, record.proxied_status))
        .collect();
    assert_eq!(legs, [(Outcome::Match, Some(200), Some(200))]);
    assert_eq!(after, before);
    Ok(())
}

/// Presence does not depend on read permission: an unreadable live transcript stays live and
/// unparseable even when it has a readable archive.
#[cfg(unix)]
#[test]
fn an_unreadable_live_transcript_still_counts_as_live() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let text = small_transcript()?;
    let status = row_fixture(&text, async |home, pool, primary, url| {
        without_disk_discovery(url)?;
        let archives = home.join("session_transcripts");
        fs::create_dir_all(&archives)?;
        write_blocked_gzip(
            &mut Cursor::new(text.as_bytes()),
            &archives.join("synthetic-session.jsonl.gz"),
            65536,
        )?;
        fs::set_permissions(primary, fs::Permissions::from_mode(0o000))?;
        let door = front_door(home, pool, RouteBackend::Native)?;
        let (_, status) =
            response_json(request(&door, "GET", SESSION, "transcript/status").await?)?;
        Ok(status)
    })?;
    assert_eq!(
        (
            &status["live_exists"],
            &status["availability"],
            &status["content_state"],
        ),
        (&json!(true), &json!("live"), &json!("unparseable"))
    );
    Ok(())
}

/// The Compare log confirms the native leg ran against the missing archive directory.
#[test]
fn reads_without_an_archive_directory_create_nothing() -> Result<()> {
    use axum::http::header::CONTENT_TYPE;
    use gobby_daemon::front_door::compare::{Record, log_path};

    let text = small_transcript()?;
    let (status, raw, tool, log, created) =
        row_fixture(&text, async |home, pool, primary, url| {
            without_disk_discovery(url)?;
            fs::remove_file(primary)?;
            let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
            let (_, status) =
                response_json(request(&door, "GET", SESSION, "transcript/status").await?)?;
            let raw = request(&door, "GET", SESSION, "transcript").await?.0;
            let tool = local_tools(home, &pool)?
                .call(
                    "gobby-sessions",
                    "get_transcript_status",
                    operator(),
                    json!({"session_id": SESSION}),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let target = listener.local_addr()?;
            let stub = axum::Router::new()
                .fallback(|| async { ([(CONTENT_TYPE, "application/json")], "{}") });
            tokio::spawn(async move { axum::serve(listener, stub).await });
            let log = Arc::new(CompareLog::open(home)?);
            let compare = front_door_to(home, pool, RouteBackend::Compare, target, Some(log))?;
            request(&compare, "GET", SESSION, "transcript/status").await?;
            let created = home.join("session_transcripts").try_exists()?;
            Ok((
                status,
                raw,
                tool,
                fs::read_to_string(log_path(home))?,
                created,
            ))
        })?;
    assert_eq!(
        (&status["availability"], raw, &tool["exists"]),
        (&json!("missing"), 404, &json!(false))
    );
    let record: Record = serde_json::from_str(log.trim())?;
    assert_eq!(
        (record.native_status, record.proxied_status),
        (Some(200), Some(200))
    );
    assert!(!created, "a read created the archive directory");
    Ok(())
}

#[test]
fn status_cases_match_the_recorded_oracle() -> Result<()> {
    const CHILD_HOME: &str = "GOBBY_STATUS_ORACLE_CHILD_HOME";
    if std::env::var_os(CHILD_HOME).is_none() {
        let home = tempfile::tempdir()?;
        let name = format!(
            "{}::status_cases_match_the_recorded_oracle",
            module_path!().split_once("::").context("test module")?.1
        );
        // Clear the rehearsal profile so the child accepts only the fixed test hub.
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD_HOME, home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("GOBBY_HOME", home.path().join(".gobby"))
            .env_remove("GOBBY_HUB_REHEARSAL_PROFILE")
            .output()?;
        anyhow::ensure!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated status oracle: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/sessions_transcripts/cases/status.json"
    )))?;
    for case in corpus["cases"].as_array().context("status cases")? {
        row_fixture("", async |home, pool, _, url| {
            let gobby_home = home.join(".gobby");
            fs::create_dir(&gobby_home)?;
            fs::copy(home.join("machine_id"), gobby_home.join("machine_id"))?;
            if let Some(files) = case["files"].as_array() {
                for file in files {
                    let path = home.join(file["path"].as_str().context("status file path")?);
                    fs::create_dir_all(path.parent().context("status file parent")?)?;
                    if let Some(text) = file["gzip_text"].as_str() {
                        write_blocked_gzip(
                            &mut Cursor::new(text.as_bytes()),
                            &path,
                            8 * 1024 * 1024,
                        )?;
                        fs::remove_file(path.with_extension("gz.gobby-gzip-index.json"))?;
                    } else {
                        let text = file["text"]
                            .as_str()
                            .or_else(|| file["raw_text"].as_str())
                            .context("status file contents")?;
                        fs::write(path, text)?;
                    }
                }
            }
            let archive = gobby_home.join("session_transcripts");
            assert_eq!(
                archive.strip_prefix(home)?,
                Path::new(
                    case["expect"]["archive_dir"]
                        .as_str()
                        .and_then(|path| path.strip_prefix("<home>/"))
                        .context("recorded archive path")?
                )
            );
            let archive_existed = archive.try_exists()?;
            let door = front_door_over(
                &home.join("work"),
                &gobby_home,
                pool,
                RouteBackend::Native,
                "127.0.0.1:9".parse()?,
                None,
            )?;
            let queries = case["queries"].as_array().context("status queries")?;
            let answers = case["expect"]["answers"]
                .as_array()
                .context("status answers")?;
            assert_eq!(queries.len(), answers.len());
            assert_eq!(case["expect"]["session_writes"], json!([]));
            for (query, answer) in queries.iter().zip(answers) {
                assert_eq!(*query, answer["session_id"]);
                let reference = query.as_str().context("status reference")?;
                let row = &case["sessions"][reference];
                let id = if row.is_null() {
                    // The absent Python label maps to an absent, valid native UUID.
                    MISSING_SESSION
                } else {
                    SESSION
                };
                let remote = row["machine_id"] == "remote";
                if !row.is_null() {
                    let machine = if remote { REMOTE_MACHINE } else { MACHINE };
                    let source = row["source"].as_str().unwrap_or_default().to_owned();
                    let external_id = row["external_id"].as_str().unwrap_or_default().to_owned();
                    let path = row["transcript"]
                        .as_str()
                        .map(|path| home.join(path).to_string_lossy().into_owned());
                    let url = url.to_owned();
                    tokio::task::spawn_blocking(move || -> Result<()> {
                        connect_readwrite_without_grant(&url)?.execute(
                            "UPDATE sessions SET source = $2, external_id = $3, transcript_path = $4, machine_id = $5 WHERE id = $1",
                            &[&SESSION, &source, &external_id, &path, &machine],
                        )?;
                        Ok(())
                    })
                    .await??;
                }
                let before = status_case_row_snapshot(url).await?;
                let (status, mut actual) =
                    response_json(request(&door, "GET", id, "transcript/status").await?)?;
                assert_eq!(
                    status_case_row_snapshot(url).await?,
                    before,
                    "{reference} wrote a session"
                );
                let mut expected = answer["status"].clone();
                if remote {
                    // The native transport maps the reader's ownership error to HTTP 500.
                    assert_eq!(expected["error"], "RemoteSessionOwnershipError");
                    assert_eq!(status, 500, "{reference}");
                } else {
                    assert_eq!(status, 200, "{reference}");
                    assert_eq!(actual["session_id"], json!(id));
                    actual["session_id"] = query.clone();
                    if !row.is_null() && row["source"].is_null() {
                        // The recorder double permits null. The sessions table requires a string.
                        assert!(expected["session_source"].is_null());
                        expected["session_source"] = json!("");
                    }
                    assert_eq!(actual, expected, "{reference}");
                }
            }
            assert_eq!(
                archive.try_exists()?,
                archive_existed,
                "archive directory changed during status"
            );
            Ok(())
        })?;
    }
    Ok(())
}

async fn status_case_row_snapshot(url: &str) -> Result<String> {
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || {
        let row = connect_readwrite_without_grant(&url)?.query_one(
            "SELECT to_jsonb(s)::text FROM sessions s WHERE id = $1",
            &[&SESSION],
        )?;
        Ok(row.try_get(0)?)
    })
    .await?
}

#[cfg(unix)]
const MESSAGE_TOOLS: [&str; 2] = ["get_session_messages", "search_session_messages"];

#[cfg(unix)]
fn one_message(text: &str) -> String {
    let line = json!({"type": "user", "uuid": "synthetic-1", "timestamp": "2026-01-01T00:00:00Z",
        "message": {"role": "user", "content": text}});
    format!("{line}\n")
}

/// Archive one synthetic message at `path` with no seek index beside it.
#[cfg(unix)]
fn archive_without_index(path: &Path, text: &str) -> Result<()> {
    let staging = tempfile::tempdir()?;
    let staged = staging.path().join("staged.jsonl.gz");
    write_blocked_gzip(&mut Cursor::new(one_message(text)), &staged, 65536)?;
    fs::copy(&staged, path)?;
    Ok(())
}

/// The rendered page over HTTP, then each message tool's answer.
#[cfg(unix)]
async fn message_reads(home: &Path, pool: &Arc<Pool>) -> Result<Vec<(&'static str, Value)>> {
    let door = front_door(home, Arc::clone(pool), RouteBackend::Native)?;
    let (_, page) = response_json(request(&door, "GET", SESSION, "messages").await?)?;
    let mut answers = vec![("http", page)];
    for name in MESSAGE_TOOLS {
        answers.push((name, message_tool(home, pool, name).await?));
    }
    Ok(answers)
}

#[cfg(unix)]
async fn message_tool(home: &Path, pool: &Arc<Pool>, name: &str) -> Result<Value> {
    let mut args = json!({"session_id": SESSION});
    if name == "search_session_messages" {
        args["query"] = json!("Synthetic");
    }
    let answer = local_tools(home, pool)?
        .call("gobby-sessions", name, operator(), args)
        .await;
    Ok(answer.unwrap_or_else(|error| json!({"tool_error": error.to_string()})))
}

/// A rendered read of an archive that has no seek index answers from it and leaves the
/// archive directory as it was: no rewrite, no index, no mode change.
#[cfg(unix)]
#[test]
fn message_reads_never_write_the_archive() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use axum::http::header::CONTENT_TYPE;
    use gobby_daemon::front_door::compare::{Record, log_path};

    let (reads, log, before, after) = row_fixture(
        &one_message("Synthetic live."),
        async |home, pool, primary, _| {
            fs::remove_file(primary)?;
            let archives = home.join("session_transcripts");
            fs::create_dir_all(&archives)?;
            let archive = archives.join("synthetic-session.jsonl.gz");
            archive_without_index(&archive, "Synthetic archived.")?;
            fs::set_permissions(&archive, fs::Permissions::from_mode(0o600))?;
            let files = || -> Result<Vec<_>> {
                let mut files = Vec::new();
                for entry in fs::read_dir(&archives)? {
                    let entry = entry?;
                    let metadata = entry.metadata()?;
                    files.push((
                        entry.file_name(),
                        metadata.ino(),
                        metadata.permissions().mode() & 0o777,
                        metadata.modified()?,
                        fs::read(entry.path())?,
                    ));
                }
                files.sort();
                Ok(files)
            };
            let before = files()?;

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let target = listener.local_addr()?;
            let stub = axum::Router::new()
                .fallback(|| async { ([(CONTENT_TYPE, "application/json")], "{}") });
            tokio::spawn(async move { axum::serve(listener, stub).await });
            let log = Arc::new(CompareLog::open(home)?);
            let backend = RouteBackend::Compare;
            let compare = front_door_to(home, Arc::clone(&pool), backend, target, Some(log))?;
            request(&compare, "GET", SESSION, "messages").await?;
            let reads = message_reads(home, &pool).await?;
            Ok((reads, fs::read_to_string(log_path(home))?, before, files()?))
        },
    )?;
    assert_eq!(
        after, before,
        "a message read wrote to the archive directory"
    );
    let record: Record = serde_json::from_str(log.trim())?;
    assert_eq!(
        record.native_status,
        Some(200),
        "the Compare native leg ran"
    );
    let answered: Vec<_> = reads
        .iter()
        .map(|(read, answer)| {
            let archived = answer.to_string().contains("Synthetic archived.");
            (*read, answer["returned_count"].clone(), archived)
        })
        .collect();
    assert_eq!(
        answered,
        [
            ("http", json!(1), true),
            ("get_session_messages", json!(1), true),
            ("search_session_messages", json!(1), true),
        ]
    );
    Ok(())
}

/// Coordinator ruling, 2026-12-11: a final symbolic link is not a transcript for the rendered
/// reads either. A linked live file falls through to the archive, and a linked archive to an
/// empty page.
#[cfg(unix)]
#[test]
fn message_reads_refuse_final_symlinks() -> Result<()> {
    let (live, archive) = row_fixture(
        &one_message("Synthetic live."),
        async |home, pool, primary, _| {
            let linked = home.join("linked.jsonl");
            fs::write(&linked, one_message("Synthetic linked."))?;
            fs::remove_file(primary)?;
            std::os::unix::fs::symlink(&linked, primary)?;
            let archives = home.join("session_transcripts");
            fs::create_dir_all(&archives)?;
            let archive = archives.join("synthetic-session.jsonl.gz");
            archive_without_index(&archive, "Synthetic archived.")?;
            let live = message_reads(home, &pool).await?;

            fs::remove_file(primary)?;
            let elsewhere = home.join("elsewhere.jsonl.gz");
            fs::rename(&archive, &elsewhere)?;
            std::os::unix::fs::symlink(&elsewhere, &archive)?;
            Ok((live, message_reads(home, &pool).await?))
        },
    )?;
    let answered = |reads: &[(&'static str, Value)]| -> Vec<_> {
        reads
            .iter()
            .map(|(read, answer)| {
                let text = answer.to_string();
                (
                    *read,
                    answer["returned_count"].clone(),
                    text.contains("Synthetic linked."),
                    text.contains("Synthetic archived."),
                )
            })
            .collect()
    };
    assert_eq!(
        (answered(&live), answered(&archive)),
        (
            vec![
                ("http", json!(1), false, true),
                ("get_session_messages", json!(1), false, true),
                ("search_session_messages", json!(1), false, true),
            ],
            vec![
                ("http", json!(0), false, false),
                ("get_session_messages", json!(0), false, false),
                ("search_session_messages", json!(0), false, false),
            ],
        )
    );
    Ok(())
}

/// Record `path` as the fixture session's transcript.
#[cfg(unix)]
async fn record_path(pool: &Pool, path: &Path) -> Result<()> {
    let path = path.to_str().context("recorded path")?;
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET transcript_path = $2 WHERE id = $1",
            &[&SESSION, &path],
        )
        .await?;
    Ok(())
}

/// Archive `text` as the fixture session's transcript.
fn archive_text(home: &Path, text: &str) -> Result<()> {
    let archives = home.join("session_transcripts");
    fs::create_dir_all(&archives)?;
    write_blocked_gzip(
        &mut Cursor::new(text.as_bytes()),
        &archives.join("synthetic-session.jsonl.gz"),
        65536,
    )?;
    Ok(())
}

/// Coordinator ruling, 2026-12-12: a recorded path outside the transcript folders answers as a
/// missing file does.
#[cfg(unix)]
#[test]
fn recorded_transcripts_answer_by_their_folder() -> Result<()> {
    let live = one_message("Synthetic outside.");
    let archived = one_message("Synthetic archived.");
    let cases = ["outside", "parent", "linked folder", "hard link"];
    let (missing, kept) = row_fixture("", async |home, pool, primary, url| {
        without_disk_discovery(url)?;
        let root = primary.parent().context("fixture root")?;
        let outside = home.join("outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("live.jsonl"), &live)?;
        std::os::unix::fs::symlink(&outside, root.join("linked"))?;
        fs::write(outside.join("paired.jsonl"), &live)?;
        fs::hard_link(outside.join("paired.jsonl"), root.join("paired.jsonl"))?;
        let paths = [
            outside.join("live.jsonl"),
            root.join("../outside/live.jsonl"),
            root.join("linked/live.jsonl"),
            root.join("paired.jsonl"),
        ];
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let mut answers = [Vec::new(), Vec::new()];
        for (index, answers) in answers.iter_mut().enumerate() {
            if index == 1 {
                archive_text(home, &archived)?;
            }
            for (case, path) in cases.iter().zip(&paths) {
                record_path(&pool, path).await?;
                let (_, status) =
                    response_json(request(&door, "GET", SESSION, "transcript/status").await?)?;
                let (code, body) = request(&door, "GET", SESSION, "transcript").await?;
                let raw = (code == 200).then(|| String::from_utf8_lossy(&body).into_owned());
                answers.push((*case, status["availability"].clone(), code, raw));
            }
        }
        let [missing, kept] = answers;
        Ok((missing, kept))
    })?;
    assert_eq!(
        missing,
        cases.map(|case| (case, json!("missing"), 404, None))
    );
    assert_eq!(
        kept,
        cases.map(|case| (case, json!("archive_only"), 200, Some(archived.clone())))
    );
    Ok(())
}

/// Discovery follows a linked project folder, so what it finds is confined too.
#[cfg(unix)]
#[test]
fn discovered_transcripts_answer_by_their_folder() -> Result<()> {
    let status = row_fixture("", async |home, pool, primary, _| {
        let root = primary.parent().context("fixture root")?;
        let outside = home.join("outside");
        fs::create_dir(&outside)?;
        fs::write(
            outside.join("synthetic-session.jsonl"),
            one_message("Synthetic outside."),
        )?;
        std::os::unix::fs::symlink(&outside, root.join("project"))?;
        fs::remove_file(primary)?;
        let door = front_door(home, pool, RouteBackend::Native)?;
        Ok(response_json(request(&door, "GET", SESSION, "transcript/status").await?)?.1)
    })?;
    assert_eq!(
        (&status["live_exists"], &status["availability"]),
        (&json!(false), &json!("missing"))
    );
    Ok(())
}

/// A refused restore answers as one without an archive does, and leaves nothing behind.
#[cfg(unix)]
#[test]
fn restores_answer_by_their_folder() -> Result<()> {
    let text = one_message("Synthetic archived.");
    let refused =
        recording("sessions_http_restore_transcript_no_file")?["response"]["body"].clone();
    let cases = ["outside", "parent", "linked folder"];
    let (http, tools, root_created, created) = row_fixture("", async |home, pool, primary, _| {
        let root = primary.parent().context("fixture root")?;
        let outside = home.join("outside");
        fs::create_dir(&outside)?;
        std::os::unix::fs::symlink(&outside, root.join("linked"))?;
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;

        record_path(&pool, &outside.join("new/long.jsonl")).await?;
        request(&door, "POST", SESSION, "restore-transcript").await?;
        let root_created = home.join("session_transcripts").try_exists()?;

        archive_text(home, &text)?;
        let mut http = Vec::new();
        let mut tools = Vec::new();
        for (index, (case, folder)) in cases
            .iter()
            .zip([
                outside.clone(),
                root.join("../outside"),
                root.join("linked"),
            ])
            .enumerate()
        {
            // Separate names, so that one case's write cannot refuse the next case.
            record_path(&pool, &folder.join(format!("http-{index}/long.jsonl"))).await?;
            let answer =
                response_json(request(&door, "POST", SESSION, "restore-transcript").await?)?;
            http.push((*case, answer));
            record_path(&pool, &folder.join(format!("tool-{index}/long.jsonl"))).await?;
            let answer = local_tools(home, &pool)?
                .call(
                    "gobby-sessions",
                    "restore_session_transcript",
                    operator(),
                    json!({"session_id": SESSION}),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            tools.push((*case, answer));
        }
        let created = fs::read_dir(&outside)?.count();
        Ok((http, tools, root_created, created))
    })?;
    assert_eq!(http, cases.map(|case| (case, (404, refused.clone()))));
    assert_eq!(
        tools,
        cases.map(|case| (
            case,
            json!({
                "error": "No archive found or original file still exists",
                "session_id": SESSION,
            })
        ))
    );
    assert_eq!((root_created, created), (false, 0));
    Ok(())
}

/// Guards, passing before the fix too: a restore creates the missing folders inside a transcript
/// folder, and an operator's own target may be anywhere (coordinator ruling, 2026-12-12).
#[cfg(unix)]
#[test]
fn an_allowed_restore_creates_its_folders() -> Result<()> {
    let text = one_message("Synthetic archived.");
    let (status, inside, tool, chosen) = row_fixture("", async |home, pool, primary, _| {
        archive_text(home, &text)?;
        let inside = primary.with_file_name("new").join("deep/long.jsonl");
        record_path(&pool, &inside).await?;
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let (status, _) = request(&door, "POST", SESSION, "restore-transcript").await?;
        let chosen = home.join("chosen/deep/long.jsonl");
        let tool = local_tools(home, &pool)?
            .call(
                "gobby-sessions",
                "restore_session_transcript",
                operator(),
                json!({"session_id": SESSION, "target_path": chosen}),
            )
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok((
            status,
            fs::read_to_string(inside)?,
            tool["status"].clone(),
            fs::read_to_string(chosen)?,
        ))
    })?;
    assert_eq!(
        (status, inside, tool, chosen),
        (200, text.clone(), json!("restored"), text)
    );
    Ok(())
}

/// `gobby sessions restore --all` (#26880), on this file's fixtures.
#[cfg(unix)]
#[path = "sessions_restore_all.rs"]
mod restore_all;
