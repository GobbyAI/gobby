//! `gobby sessions restore --path`, ported dormant from `src/gobby/cli/sessions.py`.
//!
//! The reference resolves through the daemon's session lookup, the archived transcript streams
//! from the native transcript route's archive-only answer, and gclient writes it to the
//! operator's path. Nothing posts to restore-transcript, so no processing state resets. A
//! scripted local server answers each request, so the bodies can be raw, unmarked or cut
//! short. Every session, daemon and folder here is synthetic.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::sessions_verbs::cli_golden::CliGolden;
use gobby_client::command::{
    operator::{OperatorClient, OperatorOutput},
    sessions,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
const SESSION: &str = "a3110000-0000-4000-8000-000000000001";
const LOOKUP_PATH: &str = "/api/mcp/gobby-sessions/tools/get_session";
const MISSING: &str = "No archive found or original file still exists.\n";
const INVALID: &str = "Error: daemon returned an invalid restore response\n";
const LOGIN_HINT: &str =
    "Error: operator API key unavailable or unregistered; run: gobby auth login\n";

fn archive_target(session: &str) -> String {
    format!("/api/sessions/{session}/transcript?source=archive")
}

/// One scripted answer, written whole and followed by a close.
enum Reply {
    Json(u16, Value),
    /// A 200 archive body; `marked` adds the archive-source header.
    Archive(Vec<u8>, bool),
    /// A marked 200 whose stream ends before its declared length.
    Broken(Vec<u8>),
    /// A marked 200 archive, sent only after another writer creates this file.
    Raced(Vec<u8>, PathBuf),
    /// A marked archive body under a chosen status.
    Status(u16, Vec<u8>),
    /// A marked 200 that sends half its body and then never finishes.
    #[cfg(unix)]
    Stalled(Vec<u8>),
    /// A JSON answer from the restore-all route; `marked` adds the batch header.
    Batch(u16, Value, bool),
}

impl Reply {
    fn wire(&self) -> Vec<u8> {
        let (status, kind, extra, body, declared) = match self {
            Self::Json(status, value) => {
                let body = value.to_string().into_bytes();
                let length = body.len();
                (*status, "application/json", "", body, length)
            }
            #[cfg(unix)]
            Self::Raced(bytes, _) | Self::Stalled(bytes) => (
                200,
                "application/x-ndjson",
                "x-gobby-transcript-source: archive\r\n",
                bytes.clone(),
                bytes.len(),
            ),
            #[cfg(not(unix))]
            Self::Raced(bytes, _) => (
                200,
                "application/x-ndjson",
                "x-gobby-transcript-source: archive\r\n",
                bytes.clone(),
                bytes.len(),
            ),
            Self::Archive(bytes, marked) => {
                let extra = if *marked {
                    "x-gobby-transcript-source: archive\r\n"
                } else {
                    ""
                };
                (
                    200,
                    "application/x-ndjson",
                    extra,
                    bytes.clone(),
                    bytes.len(),
                )
            }
            Self::Broken(bytes) => (
                200,
                "application/x-ndjson",
                "x-gobby-transcript-source: archive\r\n",
                bytes.clone(),
                bytes.len() + 64,
            ),
            Self::Status(status, bytes) => (
                *status,
                "application/x-ndjson",
                "x-gobby-transcript-source: archive\r\n",
                bytes.clone(),
                bytes.len(),
            ),
            Self::Batch(status, value, marked) => {
                let body = value.to_string().into_bytes();
                let length = body.len();
                let extra = if *marked {
                    "x-gobby-restore-batch: native\r\n"
                } else {
                    ""
                };
                (*status, "application/json", extra, body, length)
            }
        };
        let mut wire = format!(
            "HTTP/1.1 {status} Scripted\r\ncontent-type: {kind}\r\n{extra}content-length: {declared}\r\nconnection: close\r\n\r\n"
        )
        .into_bytes();
        wire.extend_from_slice(&body);
        wire
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    method: String,
    target: String,
    body: Option<Value>,
}

/// A local server that answers requests in order from a script, one per connection.
struct RawDaemon {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl RawDaemon {
    async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let mut replies = VecDeque::from(replies);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some(request) = read_request(&mut stream).await else {
                    continue;
                };
                record.lock().expect("seen").push(request);
                let reply = replies
                    .pop_front()
                    .unwrap_or(Reply::Json(599, json!({"detail": "unscripted"})));
                if let Reply::Raced(_, path) = &reply {
                    std::fs::write(path, "theirs\n").expect("racing writer");
                }
                let wire = reply.wire();
                #[cfg(unix)]
                if let Reply::Stalled(bytes) = &reply {
                    let sent = wire.len() - bytes.len() / 2;
                    let _ = stream.write_all(&wire[..sent]).await;
                    let _ = stream.flush().await;
                    std::future::pending::<()>().await;
                }
                let _ = stream.write_all(&wire).await;
                let _ = stream.shutdown().await;
            }
        });
        Self { url, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen").clone()
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<Seen> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    let head_end = loop {
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target) = (first.next()?.to_owned(), first.next()?.to_owned());
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < head_end + length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body = serde_json::from_slice(&buffer[head_end..]).ok();
    Some(Seen {
        method,
        target,
        body,
    })
}

fn project_dir() -> TempDir {
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let dot = cwd.path().join(".gobby");
    std::fs::create_dir(&dot).expect("project marker directory");
    std::fs::write(dot.join("project.json"), json!({"id": PROJECT}).to_string())
        .expect("project marker");
    cwd
}

fn found(id: &str, external_id: Value, transcript_path: Value) -> Reply {
    Reply::Json(
        200,
        json!({"success": true, "result": {
            "found": true,
            "id": id,
            "ref": "#1",
            "external_id": external_id,
            "transcript_path": transcript_path,
        }}),
    )
}

fn row(transcript_path: Value) -> Reply {
    found(SESSION, json!("ext-1"), transcript_path)
}

fn archived(bytes: &[u8]) -> Reply {
    Reply::Archive(bytes.to_vec(), true)
}

async fn run(args: &[&str], cwd: &Path, daemon: &RawDaemon) -> OperatorOutput {
    let client = OperatorClient::new(&daemon.url, Some("operator")).expect("operator client");
    let args: Vec<String> = std::iter::once("restore")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    sessions::run(&args, cwd, &client).await
}

fn lookup_then_archive(daemon: &RawDaemon, reference: &str, session: &str) {
    let seen = daemon.seen();
    assert_eq!(
        seen,
        vec![
            Seen {
                method: "POST".into(),
                target: LOOKUP_PATH.into(),
                body: Some(json!({"session_id": reference})),
            },
            Seen {
                method: "GET".into(),
                target: archive_target(session),
                body: None,
            },
        ]
    );
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| entry.expect("entry").path())
        .collect();
    names.sort();
    names
}

/// Bytes that are not UTF-8 and span several read chunks.
fn binary_transcript() -> Vec<u8> {
    (0..300_000u32)
        .map(|index| u8::try_from(index % 251).expect("below 251"))
        .collect()
}

#[tokio::test]
async fn restore_path_goldens_replay_through_the_archive_download() {
    for name in [
        "cli_v3_sessions_restore_archived",
        "cli_v3_sessions_restore_missing_archive",
        "cli_v3_sessions_restore_unknown_session",
    ] {
        let case = CliGolden::load(name).expect("recorded restore command");
        let home = tempfile::tempdir().expect("home root");
        let root = home.path().to_str().expect("utf-8 temp path").to_owned();
        let argv: Vec<String> = case.invocation.argv[1..]
            .iter()
            .map(|arg| arg.replace("@root:home@", &root))
            .collect();
        let session = argv[1].clone();
        let lookup = match name {
            "cli_v3_sessions_restore_unknown_session" => {
                Reply::Json(200, json!({"success": true, "result": {"found": false}}))
            }
            _ => found(&session, json!("cli-fixture-transcript"), Value::Null),
        };
        let download = match name {
            "cli_v3_sessions_restore_archived" => archived(b"{\"type\":\"user\"}\n"),
            _ => Reply::Json(404, json!({"detail": "No transcript archive found"})),
        };
        let daemon = RawDaemon::start(vec![lookup, download]).await;
        let cwd = project_dir();
        let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
        let output = run(&args, cwd.path(), &daemon).await;
        let mask = |text: &str| {
            text.replace(&root, "@root:home@")
                .replace(&session, "@uuid:1@")
        };
        case.assert_output(output.exit, &mask(&output.stdout), &mask(&output.stderr));
        match name {
            "cli_v3_sessions_restore_archived" => {
                lookup_then_archive(&daemon, &session, &session);
                assert_eq!(
                    std::fs::read(home.path().join("restored-archive.jsonl")).expect("restored"),
                    b"{\"type\":\"user\"}\n"
                );
            }
            "cli_v3_sessions_restore_missing_archive" => {
                lookup_then_archive(&daemon, &session, &session);
                assert!(entries(home.path()).is_empty(), "{name} wrote a file");
            }
            _ => {
                assert_eq!(daemon.seen().len(), 1, "{name}");
                assert!(entries(home.path()).is_empty(), "{name} wrote a file");
            }
        }
    }
}

#[tokio::test]
async fn restore_path_writes_the_archive_bytes_owner_only_into_new_folders() {
    let bytes = binary_transcript();
    let daemon = RawDaemon::start(vec![row(Value::Null), archived(&bytes)]).await;
    let cwd = project_dir();
    let out = tempfile::tempdir().expect("out root");
    let target = out.path().join("deep/er/restored.jsonl");
    let shown = target.to_str().expect("utf-8 temp path");
    let output = run(&["#1", "--path", shown], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout, output.stderr),
        (
            0,
            format!("Restored a3110000-000 -> {shown}\n\nRestored 1 transcript(s)\n"),
            String::new()
        )
    );
    lookup_then_archive(&daemon, "#1", SESSION);
    assert_eq!(std::fs::read(&target).expect("restored"), bytes);
    assert_eq!(
        entries(target.parent().expect("parent")),
        vec![target.clone()],
        "only the restored file remains"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn restore_path_json_lists_the_path_as_typed_and_text_escapes_it() {
    let out = tempfile::tempdir().expect("out root");
    let plain = out.path().join("plain.jsonl");
    let odd = out.path().join("odd\u{1b}[2J.jsonl");
    let daemon = RawDaemon::start(vec![
        row(json!("/synthetic/recorded.jsonl")),
        archived(b"a\n"),
        row(json!("/synthetic/recorded.jsonl")),
        archived(b"b\n"),
    ])
    .await;
    let cwd = project_dir();
    let plain_text = plain.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "-p", plain_text, "--json"], cwd.path(), &daemon).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let listed: Value = serde_json::from_str(&output.stdout).expect("json list");
    assert_eq!(
        listed,
        json!([{"session_id": SESSION, "path": plain_text, "status": "restored"}])
    );
    let odd_text = odd.to_str().expect("utf-8 temp path");
    let output = run(
        &[SESSION, &format!("--path={odd_text}")],
        cwd.path(),
        &daemon,
    )
    .await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "Restored a3110000-000 -> {}\n\nRestored 1 transcript(s)\n",
            odd_text.replace('\u{1b}', "\\u{1b}")
        )
    );
    assert_eq!(std::fs::read(&plain).expect("plain"), b"a\n");
    assert_eq!(std::fs::read(&odd).expect("odd"), b"b\n");
    assert!(daemon
        .seen()
        .iter()
        .all(|seen| !seen.target.contains("restore-transcript")));
}

#[tokio::test]
async fn restore_path_refuses_an_existing_file_before_any_download() {
    let out = tempfile::tempdir().expect("out root");
    let existing = out.path().join("existing.jsonl");
    std::fs::write(&existing, "keep\n").expect("existing file");
    #[cfg(unix)]
    let targets = {
        let linked = out.path().join("linked.jsonl");
        std::os::unix::fs::symlink(&existing, &linked).expect("symlink to a file");
        [existing.clone(), linked]
    };
    #[cfg(windows)]
    let targets = [existing.clone()];
    for target in targets {
        let daemon = RawDaemon::start(vec![row(Value::Null), archived(b"new\n")]).await;
        let cwd = project_dir();
        let shown = target.to_str().expect("utf-8 temp path");
        let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", MISSING),
            "{shown}"
        );
        assert_eq!(daemon.seen().len(), 1, "only the lookup ran for {shown}");
        assert_eq!(std::fs::read(&existing).expect("existing"), b"keep\n");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn restore_path_never_writes_through_a_dangling_symlink() {
    let out = tempfile::tempdir().expect("out root");
    let pointed = out.path().join("pointed.jsonl");
    let link = out.path().join("dangling.jsonl");
    std::os::unix::fs::symlink(&pointed, &link).expect("dangling symlink");
    let daemon = RawDaemon::start(vec![row(Value::Null), archived(b"new\n")]).await;
    let cwd = project_dir();
    let shown = link.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", MISSING)
    );
    assert!(!pointed.exists(), "nothing written through the link");
    assert_eq!(std::fs::read_link(&link).expect("link kept"), pointed);
    assert_eq!(entries(out.path()), vec![link]);
}

#[tokio::test]
async fn restore_path_refuses_an_unmarked_answer_before_any_write() {
    let out = tempfile::tempdir().expect("out root");
    let target = out.path().join("new-folder/restored.jsonl");
    let daemon = RawDaemon::start(vec![
        row(Value::Null),
        Reply::Archive(b"live bytes\n".to_vec(), false),
    ])
    .await;
    let cwd = project_dir();
    let shown = target.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", INVALID)
    );
    assert!(entries(out.path()).is_empty(), "no folder or file created");
}

#[tokio::test]
async fn restore_path_cut_short_stream_leaves_no_file() {
    let out = tempfile::tempdir().expect("out root");
    let target = out.path().join("restored.jsonl");
    let daemon = RawDaemon::start(vec![row(Value::Null), Reply::Broken(binary_transcript())]).await;
    let cwd = project_dir();
    let shown = target.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", MISSING)
    );
    assert!(entries(out.path()).is_empty(), "partial output removed");
}

/// The early existing-file check is behavior, not the write guard: a file that appears at
/// the target while the archive streams is kept, and the stage is cleaned up.
#[tokio::test]
async fn restore_path_never_replaces_a_file_that_appears_mid_download() {
    let out = tempfile::tempdir().expect("out root");
    let target = out.path().join("restored.jsonl");
    let daemon = RawDaemon::start(vec![
        row(Value::Null),
        Reply::Raced(binary_transcript(), target.clone()),
    ])
    .await;
    let cwd = project_dir();
    let shown = target.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", MISSING)
    );
    lookup_then_archive(&daemon, SESSION, SESSION);
    assert_eq!(std::fs::read(&target).expect("theirs"), b"theirs\n");
    assert_eq!(entries(out.path()), vec![target]);
}

/// As with Python's `Path`, a trailing separator or `.` names the file itself. The output
/// keeps the path as typed.
#[tokio::test]
async fn restore_path_reads_a_trailing_separator_or_dot_as_the_file_itself() {
    for suffix in ["/", "/."] {
        let out = tempfile::tempdir().expect("out root");
        let target = out.path().join("out.jsonl");
        let typed = format!("{}{suffix}", target.to_str().expect("utf-8 temp path"));
        let daemon = RawDaemon::start(vec![row(Value::Null), archived(b"a\n")]).await;
        let cwd = project_dir();
        let output = run(&[SESSION, "--path", &typed], cwd.path(), &daemon).await;
        assert_eq!(
            (output.exit, output.stdout, output.stderr),
            (
                0,
                format!("Restored a3110000-000 -> {typed}\n\nRestored 1 transcript(s)\n"),
                String::new()
            ),
            "{typed}"
        );
        assert_eq!(std::fs::read(&target).expect("restored"), b"a\n");
        assert_eq!(entries(out.path()), vec![target]);
    }
}

/// A name near the file system's limit restores, because the stage name never grows with it.
#[tokio::test]
async fn restore_path_accepts_a_long_name_the_stage_never_lengthens() {
    let out = tempfile::tempdir().expect("out root");
    let target = out.path().join(format!("{}.jsonl", "n".repeat(224)));
    let daemon = RawDaemon::start(vec![row(Value::Null), archived(b"long\n")]).await;
    let cwd = project_dir();
    let shown = target.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stderr.as_str()),
        (0, ""),
        "a 230-byte name restores"
    );
    assert_eq!(std::fs::read(&target).expect("restored"), b"long\n");
    assert_eq!(entries(out.path()), vec![target]);
}

/// Only a marked 200 is an archive. Any other success status is refused before a folder or
/// file is made.
#[tokio::test]
async fn restore_path_refuses_a_marked_answer_other_than_200_before_any_folder() {
    let out = tempfile::tempdir().expect("out root");
    let target = out.path().join("new-folder/restored.jsonl");
    let daemon = RawDaemon::start(vec![
        row(Value::Null),
        Reply::Status(206, b"partial\n".to_vec()),
    ])
    .await;
    let cwd = project_dir();
    let shown = target.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", INVALID)
    );
    lookup_then_archive(&daemon, SESSION, SESSION);
    assert!(entries(out.path()).is_empty(), "no folder or file created");
}

/// Waits until something in `dir`, or in a folder directly inside it, holds bytes, and
/// returns `dir`'s entries with their metadata at that moment, while the download is still
/// live: dropping it afterwards removes the stage.
#[cfg(unix)]
async fn staged_entries(dir: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let holds_bytes = |path: &Path| path.metadata().is_ok_and(|meta| meta.len() > 0);
    for _ in 0..1000 {
        let found = entries(dir);
        let written = found.iter().any(|entry| {
            if entry.is_dir() {
                entries(entry).iter().any(|inner| holds_bytes(inner))
            } else {
                holds_bytes(entry)
            }
        });
        if written {
            return found
                .into_iter()
                .map(|entry| {
                    let meta = std::fs::symlink_metadata(&entry).expect("stage metadata");
                    (entry, meta)
                })
                .collect();
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no staged bytes appeared in {}", dir.display());
}

/// The download stages in a fresh owner-only folder beside the target, never a file in the
/// target's folder, and dropping the command mid-download removes the stage.
#[cfg(unix)]
#[tokio::test]
async fn restore_path_stages_in_a_private_folder_that_a_dropped_download_removes() {
    use std::os::unix::fs::PermissionsExt;
    let out = tempfile::tempdir().expect("out root");
    let target = out.path().join("restored-transcript.jsonl");
    let daemon =
        RawDaemon::start(vec![row(Value::Null), Reply::Stalled(binary_transcript())]).await;
    let cwd = project_dir();
    let shown = target.to_str().expect("utf-8 temp path");
    let args = [SESSION, "--path", shown];
    let staged = tokio::select! {
        output = run(&args, cwd.path(), &daemon) => {
            panic!("a stalled download finished: {} {}", output.exit, output.stderr)
        }
        staged = staged_entries(out.path()) => staged,
    };
    assert_eq!(staged.len(), 1, "one stage: {staged:?}");
    let (stage, meta) = &staged[0];
    assert!(meta.is_dir(), "the stage is a folder: {}", stage.display());
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    let name = stage.file_name().expect("stage name").to_string_lossy();
    assert!(
        name.len() <= 40 && !name.contains("restored"),
        "short stage name independent of the target: {name}"
    );
    assert!(
        entries(out.path()).is_empty(),
        "the dropped download removed its stage"
    );
}

/// Named difference: where others could rename entries in the target's folder, the empty stage
/// can't be removed safely by name, so it stays beside the restored file.
#[cfg(unix)]
#[tokio::test]
async fn restore_path_keeps_the_empty_stage_where_others_could_swap_it() {
    use std::os::unix::fs::PermissionsExt;
    let out = tempfile::tempdir().expect("out root");
    let shared = out.path().join("shared");
    std::fs::create_dir(&shared).expect("shared folder");
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).expect("mode");
    let target = shared.join("restored.jsonl");
    let daemon = RawDaemon::start(vec![row(Value::Null), archived(b"kept\n")]).await;
    let cwd = project_dir();
    let shown = target.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    assert_eq!(std::fs::read(&target).expect("restored"), b"kept\n");
    let found = entries(&shared);
    assert_eq!(found.len(), 2, "{found:?}");
    let stage = found
        .iter()
        .find(|entry| **entry != target)
        .expect("the stage");
    assert!(stage.is_dir(), "{}", stage.display());
    assert!(entries(stage).is_empty(), "the stage is empty");
}

/// Named difference: on macOS a folder whose ACL passes to new folders could open the stage to
/// others, so the restore is refused with Python's text and nothing is written.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn restore_path_refuses_a_folder_whose_acl_new_folders_inherit() {
    let out = tempfile::tempdir().expect("out root");
    let shared = out.path().join("shared");
    std::fs::create_dir(&shared).expect("shared folder");
    let status = std::process::Command::new("/bin/chmod")
        .arg("+a")
        .arg("everyone allow list,search,add_file,add_subdirectory,delete_child,file_inherit,directory_inherit")
        .arg(&shared)
        .status()
        .expect("run chmod");
    assert!(status.success(), "add an inheritable ACL");
    let target = shared.join("restored.jsonl");
    let daemon = RawDaemon::start(vec![row(Value::Null), archived(b"new\n")]).await;
    let cwd = project_dir();
    let shown = target.to_str().expect("utf-8 temp path");
    let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", MISSING)
    );
    assert!(!target.exists(), "nothing restored");
}

#[tokio::test]
async fn restore_path_maps_download_refusals_and_writes_nothing() {
    for (status, body, stderr) in [
        (
            404,
            json!({"detail": "No transcript archive found"}),
            MISSING.to_owned(),
        ),
        (
            404,
            json!({"detail": "Session not found"}),
            "Session not found or missing external_id.\n".to_owned(),
        ),
        (
            403,
            json!({"detail": "Session belongs to another machine"}),
            "Error: restore refused (403): Session belongs to another machine\n".to_owned(),
        ),
        (
            422,
            json!({"detail": "Invalid transcript source"}),
            "Error: restore refused (422): Invalid transcript source\n".to_owned(),
        ),
        (
            500,
            json!({"detail": "internal secret"}),
            "Error: restore refused (500): Internal Server Error\n".to_owned(),
        ),
        (
            401,
            json!({"detail": "unauthorized"}),
            LOGIN_HINT.to_owned(),
        ),
    ] {
        let out = tempfile::tempdir().expect("out root");
        let target = out.path().join("restored.jsonl");
        let daemon = RawDaemon::start(vec![row(Value::Null), Reply::Json(status, body)]).await;
        let cwd = project_dir();
        let shown = target.to_str().expect("utf-8 temp path");
        let output = run(&[SESSION, "--path", shown], cwd.path(), &daemon).await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", stderr.as_str()),
            "{status}"
        );
        lookup_then_archive(&daemon, SESSION, SESSION);
        assert!(entries(out.path()).is_empty(), "{status} wrote a file");
    }
}

#[tokio::test]
async fn restore_path_needs_external_id_but_not_transcript_path() {
    for external_id in [json!(""), Value::Null] {
        let daemon = RawDaemon::start(vec![found(SESSION, external_id.clone(), Value::Null)]).await;
        let cwd = project_dir();
        let output = run(
            &[SESSION, "--path", "/synthetic/unused.jsonl"],
            cwd.path(),
            &daemon,
        )
        .await;
        assert_eq!(
            (output.exit, output.stdout.as_str(), output.stderr.as_str()),
            (1, "", "Session not found or missing external_id.\n"),
            "{external_id}"
        );
        assert_eq!(daemon.seen().len(), 1);
    }
}

#[tokio::test]
async fn restore_with_an_empty_path_uses_the_recorded_path_route() {
    let recorded = "/synthetic/home/transcript.jsonl";
    let route = format!("/api/sessions/{SESSION}/restore-transcript");
    let daemon = RawDaemon::start(vec![
        row(json!(recorded)),
        Reply::Json(
            200,
            json!({"status": "restored", "session_id": SESSION, "path": recorded, "size": 3}),
        ),
        row(Value::Null),
    ])
    .await;
    let cwd = project_dir();
    let output = run(&[SESSION, "--path", ""], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout, output.stderr),
        (
            0,
            format!("Restored a3110000-000 -> {recorded}\n\nRestored 1 transcript(s)\n"),
            String::new()
        )
    );
    let output = run(&[SESSION, "-p", ""], cwd.path(), &daemon).await;
    assert_eq!(
        (output.exit, output.stdout.as_str(), output.stderr.as_str()),
        (1, "", "No transcript_path for session.\n")
    );
    let targets: Vec<(String, String)> = daemon
        .seen()
        .into_iter()
        .map(|seen| (seen.method, seen.target))
        .collect();
    assert_eq!(
        targets,
        vec![
            ("POST".to_owned(), LOOKUP_PATH.to_owned()),
            ("POST".to_owned(), route),
            ("POST".to_owned(), LOOKUP_PATH.to_owned()),
        ]
    );
}

const RELATIVE_TEST: &str =
    "sessions_restore_path::restore_path_relative_and_tilde_paths_resolve_against_the_command_cwd";
const RELATIVE_CHILD: &str = "GCLIENT_TEST_RESTORE_PATH_CHILD";

/// Python opens the typed path as given: relative to the command's directory, with no
/// tilde expansion.
///
/// The parent reruns this test in a child process whose working directory and `HOME` are
/// two more temp dirs, so a join against the process directory or `HOME` lands in
/// disposable storage that the parent then checks is empty.
#[test]
fn restore_path_relative_and_tilde_paths_resolve_against_the_command_cwd() {
    if std::env::var_os(RELATIVE_CHILD).is_some() {
        return relative_child();
    }
    let outside = tempfile::tempdir().expect("process cwd");
    let home = tempfile::tempdir().expect("temp home");
    let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([RELATIVE_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .current_dir(outside.path())
        .env("HOME", home.path())
        .env(RELATIVE_CHILD, "1")
        .output()
        .expect("child test");
    assert!(
        child.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(entries(outside.path()).is_empty(), "process cwd untouched");
    assert!(entries(home.path()).is_empty(), "HOME untouched");
}

fn relative_child() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let daemon = RawDaemon::start(vec![
            row(Value::Null),
            archived(b"relative\n"),
            row(Value::Null),
            archived(b"tilde\n"),
        ])
        .await;
        let cwd = project_dir();
        for (typed, bytes) in [
            ("rel/restored.jsonl", &b"relative\n"[..]),
            ("~/restored.jsonl", b"tilde\n"),
        ] {
            let output = run(&[SESSION, "--path", typed], cwd.path(), &daemon).await;
            assert_eq!(
                (output.exit, output.stdout, output.stderr),
                (
                    0,
                    format!("Restored a3110000-000 -> {typed}\n\nRestored 1 transcript(s)\n"),
                    String::new()
                ),
                "{typed}"
            );
            assert_eq!(std::fs::read(cwd.path().join(typed)).expect(typed), bytes);
        }
    });
}

/// `gobby sessions restore --all` (#26880), on this file's scripted daemon.
#[path = "sessions_restore_all.rs"]
mod restore_all;
