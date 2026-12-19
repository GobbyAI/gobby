//! Telegram attachments against a loopback Bot API. `fixtures/telegram_attachments.json`
//! holds the answers the Bot API gave and what Python's `TelegramAdapter.send_attachment` and
//! `_download_inbound_attachment` did with them: each request (a multipart body as its text
//! fields and its file part), what each step returned or the kind of failure, and the file
//! it stored. Nothing here reaches Telegram; the fake listens on 127.0.0.1 only.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use gobby_comms::adapter::{
    AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment, OutboundAttachment,
    OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::telegram_adapter::{ChannelConfigWriter, TelegramAdapter};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use uuid::Uuid;

const TOKEN: &str = "123:fake-token";
/// The cases `fixtures/telegram_attachments.json` holds.
const CASES: usize = 45;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/telegram_attachments.json")).expect("fixture")
}

/// One answer of the fake Bot API.
enum Answer {
    /// A JSON answer.
    Json(u16, Value),
    /// A file's bytes with their length.
    Raw(u16, Vec<u8>),
    /// A file's bytes without a length: the body ends when the connection closes.
    Unsized(u16, Vec<u8>),
    /// The start of a file without a length, then nothing more until the client hangs up:
    /// only a client that stops reading once over its cap finishes.
    Stalled(u16, Vec<u8>),
}

/// What the fake heard: `[method, body]` for an API call (a multipart body as
/// `{"fields", "files"}`) and `["download", path]` for a file download, with the token
/// checked and left out of the path.
type Heard = Arc<Mutex<Vec<Value>>>;

/// How long the fake waits for each next request before it stops listening, so an answer
/// no client asks for never holds its thread.
const ACCEPT_WAIT: Duration = Duration::from_secs(20);

/// Waits up to [`ACCEPT_WAIT`] for the next connection.
fn accept(listener: &TcpListener) -> Option<TcpStream> {
    let deadline = std::time::Instant::now() + ACCEPT_WAIT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).ok()?;
                return Some(stream);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

/// Answers each request with the next of `answers`, then stops listening.
fn serve(answers: Vec<Answer>) -> (String, Heard) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let root = format!("http://{}", listener.local_addr().expect("address"));
    let heard = Heard::default();
    let record = Arc::clone(&heard);
    thread::spawn(move || {
        for answer in answers {
            let Some(mut stream) = accept(&listener) else {
                return;
            };
            let request = read_request(&mut stream);
            record.lock().expect("record").push(heard_as(&request));
            reply(&mut stream, answer);
        }
    });
    (root, heard)
}

#[derive(Default)]
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Reads one request: its head and a body of `content-length` bytes or in chunks.
fn read_request(stream: &mut TcpStream) -> Request {
    let mut buffer = Vec::new();
    let mut part = [0; 65536];
    loop {
        if let Some(end) = find(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
            let mut lines = head.split("\r\n");
            let first: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
            let headers: Vec<(String, String)> = lines
                .filter_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    Some((name.trim().to_owned(), value.trim().to_owned()))
                })
                .collect();
            let mut request = Request {
                method: first.first().copied().unwrap_or_default().to_owned(),
                path: first.get(1).copied().unwrap_or_default().to_owned(),
                headers,
                body: Vec::new(),
            };
            let rest = &buffer[end + 4..];
            let chunked = request
                .header("transfer-encoding")
                .is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
            if chunked {
                if let Some(body) = dechunk(rest) {
                    request.body = body;
                    return request;
                }
            } else {
                let length: usize = request
                    .header("content-length")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                if rest.len() >= length {
                    request.body = rest[..length].to_vec();
                    return request;
                }
            }
        }
        let read = stream.read(&mut part).unwrap_or(0);
        if read == 0 {
            return Request::default();
        }
        buffer.extend_from_slice(&part[..read]);
    }
}

/// A chunked body, once all of it has arrived.
fn dechunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = find(rest, b"\r\n")?;
        let size_text = String::from_utf8_lossy(&rest[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Some(body);
        }
        if rest.len() < size + 2 {
            return None;
        }
        body.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn heard_as(request: &Request) -> Value {
    if request.method == "GET" {
        let path = request
            .path
            .strip_prefix(&format!("/file/bot{TOKEN}/"))
            .unwrap_or("<unexpected path>");
        return json!(["download", path]);
    }
    let method = request
        .path
        .strip_prefix(&format!("/bot{TOKEN}/"))
        .unwrap_or("<unexpected path>");
    let content_type = request.header("content-type").unwrap_or_default();
    let body = if content_type.starts_with("multipart/form-data") {
        multipart(content_type, &request.body)
    } else if request.body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&request.body).unwrap_or(Value::Null)
    };
    json!([method, body])
}

/// A `multipart/form-data` body as `{"fields": {name: text}, "files": {name: {filename,
/// content_type, hex}}}`; the filename is the raw text between its quotes.
fn multipart(content_type: &str, body: &[u8]) -> Value {
    let Some(boundary) = content_type
        .split("boundary=")
        .nth(1)
        .map(|value| value.trim_matches('"'))
    else {
        return json!({"unparsed": "no boundary"});
    };
    let delimiter = format!("--{boundary}").into_bytes();
    let mut fields = Map::new();
    let mut files = Map::new();
    let mut rest = body;
    let Some(start) = find(rest, &delimiter) else {
        return json!({"unparsed": "no delimiter"});
    };
    rest = &rest[start + delimiter.len()..];
    while !rest.starts_with(b"--") {
        let Some(end) = find(rest, &delimiter) else {
            return json!({"unparsed": "unterminated part"});
        };
        let part = &rest[..end];
        rest = &rest[end + delimiter.len()..];
        let part = part.strip_prefix(b"\r\n").unwrap_or(part);
        let part = part.strip_suffix(b"\r\n").unwrap_or(part);
        let Some(split) = find(part, b"\r\n\r\n") else {
            return json!({"unparsed": "part without headers"});
        };
        let head = String::from_utf8_lossy(&part[..split]).into_owned();
        let data = &part[split + 4..];
        let mut disposition = "";
        let mut part_type = None;
        for line in head.split("\r\n") {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-disposition") {
                    disposition = value.trim();
                } else if name.trim().eq_ignore_ascii_case("content-type") {
                    part_type = Some(value.trim().to_owned());
                }
            }
        }
        let parameter = |key: &str| {
            disposition.split(';').map(str::trim).find_map(|item| {
                item.strip_prefix(key)?
                    .strip_prefix('=')
                    .map(|value| value.trim_matches('"').to_owned())
            })
        };
        let name = parameter("name").unwrap_or_default();
        match parameter("filename") {
            Some(filename) => {
                files.insert(
                    name,
                    json!({
                        "filename": filename,
                        "content_type": part_type,
                        "hex": hex::encode(data),
                    }),
                );
            }
            None => {
                fields.insert(name, json!(String::from_utf8_lossy(data)));
            }
        }
    }
    json!({"fields": fields, "files": files})
}

fn reply(stream: &mut TcpStream, answer: Answer) {
    let mut stall = false;
    let (status, content_type, body, sized) = match answer {
        Answer::Json(status, value) => (
            status,
            "application/json",
            value.to_string().into_bytes(),
            true,
        ),
        Answer::Raw(status, bytes) => (status, "application/octet-stream", bytes, true),
        Answer::Unsized(status, bytes) => (status, "application/octet-stream", bytes, false),
        Answer::Stalled(status, bytes) => {
            stall = true;
            (status, "application/octet-stream", bytes, false)
        }
    };
    let mut head = format!(
        "HTTP/1.1 {status} Answer\r\ncontent-type: {content_type}\r\nconnection: close\r\n"
    );
    if sized {
        head.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    // The adapter may hang up part way through a file it refuses.
    drop(stream.write_all(head.as_bytes()));
    drop(stream.write_all(&body));
    if stall {
        // Hold the answer open until the client hangs up; the timeout only bounds a
        // client that never does.
        drop(stream.flush());
        drop(stream.set_read_timeout(Some(Duration::from_secs(90))));
        let mut sink = [0; 1024];
        while matches!(stream.read(&mut sink), Ok(read) if read > 0) {}
    }
}

/// Removes the scratch directory holding `into`.
fn cleanup(into: &Path) {
    if let Some(dir) = into.parent() {
        drop(std::fs::remove_dir_all(dir));
    }
}

struct NoSecrets;

impl SecretLookup for NoSecrets {
    fn resolve(&self, _name: &str) -> Option<String> {
        None
    }
}

/// Refuses every store: no attachment call stores channel settings.
struct Writer;

impl ChannelConfigWriter for Writer {
    fn update<'a>(
        &'a self,
        _channel_id: Uuid,
        _values: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async { Err(AdapterError::Platform("unexpected store".to_owned())) })
    }
}

fn channel(extra: Value) -> ChannelConfig {
    let mut config_json = json!({"bot_token": TOKEN});
    config_json
        .as_object_mut()
        .expect("config")
        .extend(extra.as_object().cloned().unwrap_or_default());
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: "telegram".to_owned(),
        name: "tg".to_owned(),
        enabled: true,
        config_json: config_json.as_object().cloned().unwrap_or_default(),
        webhook_secret: None,
    }
}

fn kind(error: &AdapterError) -> &'static str {
    match error {
        AdapterError::Config(_) => "config",
        AdapterError::Platform(_) => "platform",
        AdapterError::Transient(_) => "transient",
        AdapterError::Malformed => "malformed",
        AdapterError::Unsupported => "unsupported",
    }
}

/// A failure as the fixture writes it, marked when its text shows the token.
fn failure(error: &AdapterError) -> Map<String, Value> {
    let mut shown = Map::new();
    shown.insert("error".to_owned(), json!(kind(error)));
    if error.to_string().contains("fake-token") {
        shown.insert("token_shown".to_owned(), json!(true));
    }
    shown
}

fn outbound(spec: &Value) -> OutboundMessage {
    let text = |key: &str| spec[key].as_str().map(str::to_owned);
    OutboundMessage {
        platform_destination: text("destination").unwrap_or_default(),
        content: text("content").unwrap_or_default(),
        content_type: "text".to_owned(),
        platform_thread_id: text("thread"),
        id: text("id").filter(|id| !id.is_empty()),
        session_id: None,
        metadata: spec["metadata"].as_object().cloned().unwrap_or_default(),
    }
}

fn inbound(spec: &Value) -> InboundAttachment {
    let text = |key: &str| spec[key].as_str().map(str::to_owned);
    InboundAttachment {
        platform_file_id: text("file_id").unwrap_or_default(),
        filename: text("filename"),
        content_type: text("content_type"),
        media_type: text("media_type"),
    }
}

fn answers(case: &Value) -> Vec<Answer> {
    case["answers"]
        .as_array()
        .map(|answers| {
            answers
                .iter()
                .map(|answer| {
                    let status = answer[0]
                        .as_u64()
                        .and_then(|status| u16::try_from(status).ok())
                        .unwrap_or(500);
                    match answer[2].as_str() {
                        Some(bytes) => Answer::Raw(status, hex::decode(bytes).unwrap_or_default()),
                        None => Answer::Json(status, answer[1].clone()),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A fresh directory for one case's files.
fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gcomms-attachments-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

/// A fetch's outcome: what it returned and the bytes at `into`, or the failure and whether
/// it left a file behind.
fn fetched(got: Result<FetchedAttachment, AdapterError>, into: &Path) -> Value {
    match got {
        Ok(file) => json!({"ok": {
            "filename": file.filename,
            "content_type": file.content_type,
            "size_bytes": file.size_bytes,
            "platform_path": file.platform_path,
            "hex": std::fs::read(into).map_or_else(|_| "<no file>".to_owned(), hex::encode),
        }}),
        Err(error) => {
            let mut shown = failure(&error);
            if into.exists() {
                shown.insert("left_file".to_owned(), json!(true));
            }
            Value::Object(shown)
        }
    }
}

/// Runs a fixture case's steps and returns what the fixture's `expected` records.
async fn run(case: &Value) -> Value {
    let (root, heard) = serve(answers(case));
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer));
    let dir = scratch();
    let mut results = Vec::new();
    let steps = case["steps"].as_array().cloned().unwrap_or_default();
    for (index, step) in steps.iter().enumerate() {
        let result = match step["op"].as_str().unwrap_or_default() {
            "connect" => match adapter.connect(&channel(json!({})), &NoSecrets).await {
                Ok(()) => json!({"ok": null}),
                Err(error) => Value::Object(failure(&error)),
            },
            "disconnect" => match adapter.disconnect().await {
                Ok(()) => json!({"ok": null}),
                Err(error) => Value::Object(failure(&error)),
            },
            "send" => {
                let file = dir.join(format!("send-{index}"));
                let written = match step["file_hex"].as_str() {
                    Some(bytes) => hex::decode(bytes)
                        .map_err(|error| error.to_string())
                        .and_then(|bytes| {
                            std::fs::write(&file, bytes).map_err(|error| error.to_string())
                        }),
                    None => Ok(()),
                };
                let attachment = OutboundAttachment {
                    filename: step["attachment"]["filename"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    content_type: step["attachment"]["content_type"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    platform_url: None,
                };
                match written {
                    Err(reason) => json!({"test_setup_failed": reason}),
                    Ok(()) => match adapter
                        .send_attachment(&outbound(&step["message"]), &attachment, &file)
                        .await
                    {
                        Ok(id) => json!({"ok": id}),
                        Err(error) => Value::Object(failure(&error)),
                    },
                }
            }
            "fetch" => {
                let into = dir.join(format!("fetch-{index}"));
                let max_bytes = step["max_bytes"].as_u64().unwrap_or_default();
                let got = adapter
                    .fetch_attachment(&inbound(&step["attachment"]), &into, max_bytes)
                    .await;
                fetched(got, &into)
            }
            other => json!({"unknown_step": other}),
        };
        results.push(result);
    }
    drop(std::fs::remove_dir_all(&dir));
    let requests = Value::Array(heard.lock().expect("heard").clone());
    json!({"requests": requests, "results": results})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachments_do_what_python_did() {
    let fixture = fixture();
    assert_eq!(fixture["token"], TOKEN);
    let cases = fixture["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), CASES);
    let mut differing = Vec::new();
    for case in cases {
        let got = run(case).await;
        if got != case["expected"] {
            differing.push(format!(
                "{}:\n  python {}\n  rust   {got}",
                case["name"], case["expected"]
            ));
        }
    }
    assert!(
        differing.is_empty(),
        "{} of {CASES} cases differ:\n{}",
        differing.len(),
        differing.join("\n")
    );
}

/// The Bot API answers a connect needs, then `rest`.
fn connected(rest: Vec<Answer>) -> Vec<Answer> {
    let me = json!({"ok": true, "result": {"id": 99, "username": "gobbybot"}});
    let done = json!({"ok": true, "result": true});
    let mut answers = vec![
        Answer::Json(200, me),
        Answer::Json(200, done.clone()),
        Answer::Json(200, done),
    ];
    answers.extend(rest);
    answers
}

fn file_info(path: &str) -> Answer {
    Answer::Json(
        200,
        json!({"ok": true, "result": {"file_id": "f1", "file_path": path}}),
    )
}

fn photo() -> InboundAttachment {
    InboundAttachment {
        platform_file_id: "f1".to_owned(),
        filename: Some("photo_1.jpg".to_owned()),
        content_type: Some("image/jpeg".to_owned()),
        media_type: Some("photo".to_owned()),
    }
}

/// Connects an adapter to a fake serving `rest` after the connect, with `extra` channel
/// settings, and fetches [`photo`] into a fresh directory with cap `max_bytes`.
async fn fetch_with(
    extra: Value,
    rest: Vec<Answer>,
    max_bytes: u64,
) -> (Result<FetchedAttachment, AdapterError>, Vec<Value>, PathBuf) {
    let (root, heard) = serve(connected(rest));
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer));
    adapter
        .connect(&channel(extra), &NoSecrets)
        .await
        .expect("connect");
    let into = scratch().join("file");
    let got = adapter.fetch_attachment(&photo(), &into, max_bytes).await;
    let heard = heard.lock().expect("heard").clone();
    (got, heard, into)
}

fn methods(heard: &[Value]) -> Vec<Value> {
    heard.iter().map(|request| request[0].clone()).collect()
}

/// Difference from Python: a `file_path` from `getFile` that could leave the bot's file
/// directory or change the download URL (`..`, a leading `/`, `?`, `#`, `\`, a control
/// character) is refused before any download. Python strips leading slashes and downloads
/// whatever path Telegram names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hostile_file_path_is_refused_without_a_download() {
    let hostile = [
        "..",
        "../secret",
        "photos/../../etc/passwd",
        "photos/..",
        "/photos/file_1.jpg",
        "//elsewhere.test/file_1.jpg",
        "photos/a?b.jpg",
        "photos/a#b.jpg",
        "photos\\a.jpg",
        "photos/a\nb.jpg",
        "photos/a\rb.jpg",
        "photos/a\tb.jpg",
        "photos/a\u{0}b.jpg",
        "photos/a\u{7f}b.jpg",
    ];
    for path in hostile {
        // The fake would also serve a download, so one the adapter attempts is heard.
        let spare = Answer::Raw(200, b"unexpected".to_vec());
        let (got, heard, into) = fetch_with(json!({}), vec![file_info(path), spare], 1024).await;
        assert!(
            matches!(got, Err(AdapterError::Platform(_))),
            "{path:?}: {got:?}"
        );
        assert_eq!(
            methods(&heard),
            [
                json!("getMe"),
                json!("setMyCommands"),
                json!("deleteWebhook"),
                json!("getFile")
            ],
            "{path:?}"
        );
        assert!(!into.exists(), "{path:?} left a file");
        cleanup(&into);
    }
}

/// The download goes to the adapter's own API root; no channel setting moves it. Python
/// downloads from a fixed `https://api.telegram.org` whatever root its calls use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_download_uses_the_adapters_own_root() {
    let elsewhere = "http://127.0.0.1:9";
    let (got, heard, into) = fetch_with(
        json!({
            "api_root": elsewhere,
            "api_base": elsewhere,
            "base_url": elsewhere,
            "file_base_url": elsewhere,
            "download_url": elsewhere,
        }),
        vec![
            file_info("photos/file_1.jpg"),
            Answer::Raw(200, b"JPEG".to_vec()),
        ],
        1024,
    )
    .await;
    let got = got.expect("fetched");
    assert_eq!(got.platform_path, "photos/file_1.jpg");
    assert_eq!(heard[3], json!(["getFile", {"file_id": "f1"}]));
    assert_eq!(heard[4], json!(["download", "photos/file_1.jpg"]));
    assert_eq!(std::fs::read(&into).expect("stored"), b"JPEG");
    cleanup(&into);
}

/// The cap is the caller's: a file of exactly `max_bytes` is stored and one byte more is
/// refused, leaving nothing at `into`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_callers_cap_is_inclusive() {
    let cap = 16;
    let (got, _heard, into) = fetch_with(
        json!({}),
        vec![
            file_info("photos/file_1.jpg"),
            Answer::Raw(200, vec![7; 16]),
        ],
        cap,
    )
    .await;
    assert_eq!(got.expect("at the cap").size_bytes, cap);
    assert_eq!(std::fs::read(&into).expect("stored"), vec![7; 16]);
    cleanup(&into);

    let (got, heard, into) = fetch_with(
        json!({}),
        vec![
            file_info("photos/file_1.jpg"),
            Answer::Raw(200, vec![7; 17]),
        ],
        cap,
    )
    .await;
    assert!(matches!(got, Err(AdapterError::Platform(_))), "{got:?}");
    assert_eq!(heard[4], json!(["download", "photos/file_1.jpg"]));
    assert!(!into.exists(), "an oversized file was left at into");
    cleanup(&into);
}

/// Difference from Python: an oversized file is refused while it arrives, whether or not
/// the answer states its length. Python reads the whole file before checking its size.
/// The stalled answer sends more than the cap and then nothing until the client hangs up,
/// so a client that waits for the whole body times out (`Transient`) instead of refusing
/// it (`Platform`); the failure's kind is asserted, not how long it took.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversized_download_is_refused_as_it_arrives() {
    let large = vec![b'x'; 4 * 1024 * 1024];
    let answers = [
        ("sized", Answer::Raw(200, large.clone())),
        ("unsized", Answer::Unsized(200, large)),
        ("stalled", Answer::Stalled(200, vec![b'x'; 64 * 1024])),
    ];
    for (shape, answer) in answers {
        let (got, heard, into) =
            fetch_with(json!({}), vec![file_info("photos/file_1.jpg"), answer], 16).await;
        assert!(
            matches!(got, Err(AdapterError::Platform(_))),
            "{shape}: {got:?}"
        );
        assert_eq!(heard.len(), 5, "{shape}");
        assert!(!into.exists(), "{shape}: left a file");
        cleanup(&into);
    }
}

/// No failure shows the bot token, even when Telegram's description or the file path
/// carries it; the rest of Telegram's reason survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_attachment_failure_shows_the_token() {
    let refusal = |status| {
        Answer::Json(
            status,
            json!({"ok": false, "description": format!("gone bot{TOKEN} away")}),
        )
    };
    let cases = [
        vec![refusal(200)],
        vec![refusal(400)],
        vec![
            file_info(&format!("documents/{TOKEN}.pdf")),
            Answer::Json(
                404,
                json!({"ok": false, "description": format!("no {TOKEN}")}),
            ),
        ],
    ];
    for (number, rest) in cases.into_iter().enumerate() {
        let expected_requests = 3 + rest.len();
        let (got, heard, into) = fetch_with(json!({}), rest, 1024).await;
        cleanup(&into);
        let error = got.expect_err("refused");
        let shown = error.to_string();
        assert!(
            matches!(error, AdapterError::Platform(_)),
            "case {number}: {shown}"
        );
        assert!(!shown.contains("fake-token"), "case {number}: {shown}");
        assert_eq!(heard.len(), expected_requests, "case {number}");
        if number < 2 {
            assert!(shown.contains("gone"), "case {number}: {shown}");
        }
    }

    let (root, heard) = serve(connected(vec![refusal(200)]));
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer));
    adapter
        .connect(&channel(json!({})), &NoSecrets)
        .await
        .expect("connect");
    let dir = scratch();
    let file = dir.join("pic.png");
    std::fs::write(&file, b"PNG").expect("file");
    let attachment = OutboundAttachment {
        filename: "pic.png".to_owned(),
        content_type: "image/png".to_owned(),
        platform_url: None,
    };
    let message = outbound(&json!({"destination": "123", "content": "hi"}));
    let error = adapter
        .send_attachment(&message, &attachment, &file)
        .await
        .expect_err("refused");
    let shown = error.to_string();
    assert!(matches!(error, AdapterError::Platform(_)), "{shown}");
    assert!(shown.contains("gone"), "{shown}");
    assert!(!shown.contains("fake-token"), "{shown}");
    assert_eq!(heard.lock().expect("heard").len(), 4);
    drop(std::fs::remove_dir_all(&dir));
}

/// The fake reads a multipart body as reqwest sends it, so the oracle compares what the
/// adapter sent and not how the fake parsed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_reads_reqwest_multipart() {
    let (root, heard) = serve(vec![Answer::Json(200, json!({"ok": true}))]);
    let file = reqwest::multipart::Part::bytes(vec![0, 1, 2, 255])
        .file_name("pic.png")
        .mime_str("image/png")
        .expect("mime");
    let form = reqwest::multipart::Form::new()
        .text("chat_id", "123")
        .text("caption", "a\r\nb")
        .part("photo", file);
    reqwest::Client::new()
        .post(format!("{root}/bot{TOKEN}/sendPhoto"))
        .multipart(form)
        .send()
        .await
        .expect("sent");
    assert_eq!(
        heard.lock().expect("heard")[0],
        json!(["sendPhoto", {
            "fields": {"chat_id": "123", "caption": "a\r\nb"},
            "files": {"photo": {
                "filename": "pic.png",
                "content_type": "image/png",
                "hex": "000102ff",
            }},
        }])
    );
}

/// A directory this test created itself, removed with all it holds when the test ends,
/// a failing one included.
struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    /// Creates a fresh directory under a name no other run uses; fails if it exists.
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("gcomms-paced-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).expect("scratch directory");
        Self { path }
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        // Only this directory, which `new` created exclusively.
        drop(std::fs::remove_dir_all(&self.path));
    }
}

/// How far [`ticking`] moves the paused clock at a time.
const TICK: Duration = Duration::from_secs(1);

/// The most ticks [`ticking`] gives a call before the test fails.
const MAX_TICKS: u32 = 600;

/// Runs `call` while the paused clock moves one [`TICK`] at a time, each tick only after the
/// sockets have had real time to carry what was written, so no timer fires before bytes sent
/// ahead of it arrive. Returns the call's result and the time it took on that clock.
async fn ticking<T: Send + 'static>(
    call: impl Future<Output = T> + Send + 'static,
) -> (T, Duration) {
    // An unfinished blocking task keeps the paused clock from jumping on its own.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || held.recv().ok());
    let begun = Instant::now();
    let task = tokio::spawn(call);
    let mut ticks = 0;
    loop {
        // Lets the runtime carry loopback bytes in real time while the clock stands still.
        tokio::task::spawn_blocking(|| thread::sleep(Duration::from_millis(5)))
            .await
            .expect("settle");
        if task.is_finished() {
            break;
        }
        ticks += 1;
        assert!(ticks <= MAX_TICKS, "the call never ended");
        tokio::time::advance(TICK).await;
    }
    let took = begun.elapsed();
    drop(release);
    holder.await.expect("holder");
    (task.await.expect("call"), took)
}

/// What the paced fake does with one connection.
enum Paced {
    /// Reads the request, then plays these steps until they end or the client hangs up.
    Play(Vec<Step>),
    /// Reads the request's body at most `per_tick` bytes a [`TICK`], waits `then` once all
    /// of it is in, and sends `answer`.
    SlowRead {
        per_tick: usize,
        then: Duration,
        answer: Value,
    },
}

enum Step {
    Wait(Duration),
    Write(Vec<u8>),
}

/// A JSON answer, played at once.
fn json_now(answer: Value) -> Paced {
    let body = answer.to_string();
    Paced::Play(vec![Step::Write(json_answer(&body))])
}

fn json_answer(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// What the paced fake saw, its times on the paused clock: each request's first line, the
/// steps it finished, when (from the request's head) the last slow-read body was in whole,
/// and how long the last answer took to send once its request was in.
#[derive(Default)]
struct Pacing {
    paths: Vec<String>,
    steps_done: usize,
    body_in_after: Option<Duration>,
    answering: Option<Duration>,
}

/// The receive buffer of the paced fake's sockets, so a client sending a large body is held
/// back by it rather than by however far the kernel would grow the buffer.
const PACED_RECEIVE_BUFFER: u32 = 1024 * 1024;

/// Serves one connection per answer on a task of the test's own runtime, its waits on the
/// paused clock that [`ticking`] moves.
fn serve_paced(answers: Vec<Paced>) -> (String, Arc<Mutex<Pacing>>, tokio::task::JoinHandle<()>) {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket
        .set_recv_buffer_size(PACED_RECEIVE_BUFFER)
        .expect("receive buffer");
    socket
        .bind("127.0.0.1:0".parse().expect("address"))
        .expect("bind");
    let root = format!("http://{}", socket.local_addr().expect("address"));
    let listener = socket.listen(16).expect("listen");
    let pacing = Arc::new(Mutex::new(Pacing::default()));
    let seen = Arc::clone(&pacing);
    let server = tokio::spawn(async move {
        for answer in answers {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let head = read_head_async(&mut stream).await;
            let begun = Instant::now();
            let first_line = head.lines().next().unwrap_or_default().to_owned();
            seen.lock().expect("pacing").paths.push(first_line);
            let length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            match answer {
                Paced::Play(steps) => {
                    read_body_async(&mut stream, length, usize::MAX).await;
                    let received = Instant::now();
                    for step in steps {
                        match step {
                            Step::Wait(gap) => tokio::time::sleep(gap).await,
                            Step::Write(bytes) => {
                                if stream.write_all(&bytes).await.is_err() {
                                    break;
                                }
                                let mut seen = seen.lock().expect("pacing");
                                seen.steps_done += 1;
                                seen.answering = Some(received.elapsed());
                            }
                        }
                    }
                }
                Paced::SlowRead {
                    per_tick,
                    then,
                    answer,
                } => {
                    let mut body_read = 0;
                    while body_read < length {
                        tokio::time::sleep(TICK).await;
                        body_read += read_body_async(
                            &mut stream,
                            per_tick.min(length - body_read),
                            per_tick,
                        )
                        .await;
                    }
                    seen.lock().expect("pacing").body_in_after = Some(begun.elapsed());
                    let received = Instant::now();
                    tokio::time::sleep(then).await;
                    if stream
                        .write_all(&json_answer(&answer.to_string()))
                        .await
                        .is_ok()
                    {
                        seen.lock().expect("pacing").answering = Some(received.elapsed());
                    }
                }
            }
        }
    });
    (root, pacing, server)
}

/// A request's head, a byte at a time so none of the body is read with it.
async fn read_head_async(stream: &mut tokio::net::TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let byte = stream.read_u8().await.expect("request head");
        head.push(byte);
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// Reads exactly `want` bytes in reads of at most `chunk`, and returns how many it read.
async fn read_body_async(stream: &mut tokio::net::TcpStream, want: usize, chunk: usize) -> usize {
    let mut part = vec![0; chunk.min(want).clamp(1, 1024 * 1024)];
    let mut read = 0;
    while read < want {
        let size = part.len().min(want - read);
        let got = stream.read(&mut part[..size]).await.expect("request body");
        assert!(got > 0, "the request ended early");
        read += got;
    }
    read
}

/// A connected adapter on the paced fake, which serves `rest` after the connect.
async fn paced_adapter(
    rest: Vec<Paced>,
) -> (
    Arc<TelegramAdapter>,
    Arc<Mutex<Pacing>>,
    tokio::task::JoinHandle<()>,
) {
    let me = json!({"ok": true, "result": {"id": 99, "username": "gobbybot"}});
    let done = json!({"ok": true, "result": true});
    let mut answers = vec![json_now(me), json_now(done.clone()), json_now(done)];
    answers.extend(rest);
    let (root, pacing, server) = serve_paced(answers);
    let adapter = Arc::new(TelegramAdapter::with_api_root(&root, Arc::new(Writer)));
    let connecting = Arc::clone(&adapter);
    let (connected, _) =
        ticking(async move { connecting.connect(&channel(json!({})), &NoSecrets).await }).await;
    connected.expect("connect");
    (adapter, pacing, server)
}

/// Python's limits are per phase: each read of a download gets 30 s, and the download has no
/// total limit. A file still arriving after 50 s, never silent for 30 s, is stored whole.
#[tokio::test(start_paused = true)]
async fn a_download_that_keeps_arriving_has_no_total_limit() {
    let gap = Duration::from_secs(10);
    let parts: [&[u8]; 5] = [b"JP", b"EG", b"-d", b"at", b"a!"];
    let mut steps = vec![Step::Write(
        b"HTTP/1.1 200 OK\r\ncontent-type: image/jpeg\r\ncontent-length: 10\r\nconnection: close\r\n\r\n"
            .to_vec(),
    )];
    for part in parts {
        steps.push(Step::Wait(gap));
        steps.push(Step::Write(part.to_vec()));
    }
    let file_info =
        json!({"ok": true, "result": {"file_id": "f1", "file_path": "photos/file_1.jpg"}});
    let (adapter, pacing, server) =
        paced_adapter(vec![json_now(file_info), Paced::Play(steps)]).await;
    let dir = ScratchDir::new();
    let into = dir.path.join("file");
    let target = into.clone();
    let (got, took) =
        ticking(async move { adapter.fetch_attachment(&photo(), &target, 1024).await }).await;
    let got = got.unwrap_or_else(|error| {
        panic!(
            "{error:?} after {took:?} with {} of 6 download writes made",
            pacing.lock().expect("pacing").steps_done - 4
        )
    });
    assert_eq!(got.size_bytes, 10);
    assert_eq!(std::fs::read(&into).expect("stored"), b"JPEG-data!");
    // Timed by the server, so a late accept, read or file store on real time cannot shift it.
    assert_eq!(pacing.lock().expect("pacing").answering, Some(5 * gap));
    assert!(took >= 5 * gap, "the download took only {took:?}");
    let paths = pacing.lock().expect("pacing").paths.clone();
    assert_eq!(
        paths[4],
        format!("GET /file/bot{TOKEN}/photos/file_1.jpg HTTP/1.1")
    );
    server.await.expect("server");
}

/// Python's limits are per phase: an upload has no total limit, and the answer gets 30 s
/// once the file is sent. Telegram here takes the file in slowly, so sending it takes longer
/// than 30 s, then answers 15 s after the last byte is in. The kernel's buffers can still be
/// draining when the client's last write returns, so the answer comes well inside 30 s of it.
#[tokio::test(start_paused = true)]
async fn an_upload_that_keeps_going_has_no_total_limit() {
    let per_tick = 1024 * 1024;
    let then = Duration::from_secs(15);
    let sent = json!({"ok": true, "result": {"message_id": 77}});
    let (adapter, pacing, server) = paced_adapter(vec![Paced::SlowRead {
        per_tick,
        then,
        answer: sent,
    }])
    .await;
    let dir = ScratchDir::new();
    let file = dir.path.join("pic.png");
    // Far larger than the socket buffers on both ends, so the client waits to write it.
    std::fs::write(&file, vec![7; 40 * per_tick]).expect("file");
    let attachment = OutboundAttachment {
        filename: "pic.png".to_owned(),
        content_type: "image/png".to_owned(),
        platform_url: None,
    };
    let message = outbound(&json!({"destination": "123"}));
    let upload = file.clone();
    let (got, took) = ticking(async move {
        adapter
            .send_attachment(&message, &attachment, &upload)
            .await
    })
    .await;
    let body_in_after = pacing.lock().expect("pacing").body_in_after;
    let got = got.unwrap_or_else(|error| {
        panic!("{error:?} after {took:?}; the body was in after {body_in_after:?}")
    });
    assert_eq!(got.as_deref(), Some("77"));
    let body_in_after = body_in_after.expect("the whole body");
    assert!(
        body_in_after > Duration::from_secs(30),
        "the upload took only {body_in_after:?}"
    );
    // Timed by the server, so a late accept or read on real time cannot shift it.
    assert_eq!(pacing.lock().expect("pacing").answering, Some(then));
    assert!(took >= body_in_after + then, "the call took only {took:?}");
    let paths = pacing.lock().expect("pacing").paths.clone();
    assert_eq!(paths[3], format!("POST /bot{TOKEN}/sendPhoto HTTP/1.1"));
    server.await.expect("server");
}
