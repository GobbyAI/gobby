//! The tools and vision probes of a Responses endpoint, and the slice of
//! `CodexAppServerClient` they need: JSON-RPC lines over the pipes of `codex app-server`.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use super::codex::{Codex, OwnedChild, io_text, provider_id};
use super::{
    Failure, ProbeImage, VISION_PROMPT, member, object, redact, redacted, shown, shown_hiding,
    string, text_member, truthy,
};
use crate::json::{self, Json, py_eq};
use crate::pystr;
use crate::validation::value_repr;

const CONTEXT_TOKEN: &str = "GOBBY_K3_CONTEXT_7F3A";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_GRACE: Duration = Duration::from_secs(5);
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a failed start waits for the rest of the process's stderr.
const STDERR_GRACE: Duration = Duration::from_millis(100);
const STDERR_BYTES: usize = 64 * 1024;
const STDERR_CHARACTERS: usize = 300;
const TURN_EVENTS: [&str; 8] = [
    "turn/started",
    "turn/completed",
    "turn/failed",
    "thread/closed",
    "item/started",
    "item/completed",
    "item/agentMessage/delta",
    "rawResponse/completed",
];

/// Proves that a tool call works, that a second turn sees the first, and that a new process
/// resumes the thread.
pub(super) async fn probe_tools(codex: &Codex<'_>) -> Result<(), Failure> {
    let mut first = AppServer::start(codex).await?;
    let result = probe_first_process(&mut first, codex).await;
    first.stop().await;
    let thread = result?;

    let mut resumed = AppServer::start(codex).await?;
    let result = probe_resumed_process(&mut resumed, codex, &thread).await;
    resumed.stop().await;
    result
}

async fn probe_first_process(server: &mut AppServer, codex: &Codex<'_>) -> Result<Json, Failure> {
    let thread = server.start_thread(codex, false, Some(codex)).await?;
    let prompt = format!(
        "Use the shell tool to run `printf GOBBY_K3_TOOL_OK`. Then remember the token \
         {CONTEXT_TOKEN} and reply with both outputs."
    );
    let turn = server.run_turn(&thread, &prompt, None).await?;
    if !turn.tool_started || !turn.tool_completed || !turn.text().contains("GOBBY_K3_TOOL_OK") {
        return Err("Responses tool call/result probe failed".to_owned());
    }
    let prompt = "Repeat the token I asked you to remember, with no other text.";
    let turn = server.run_turn(&thread, prompt, None).await?;
    if !turn.text().contains(CONTEXT_TOKEN) {
        return Err("Responses second-turn context probe failed".to_owned());
    }
    Ok(thread)
}

async fn probe_resumed_process(
    server: &mut AppServer,
    codex: &Codex<'_>,
    thread: &Json,
) -> Result<(), Failure> {
    let params = object([("threadId", thread.clone())]);
    let answer = server.connection.call("thread/resume", params).await?;
    checked_thread(&answer.result, Some(codex), "thread resume")?;
    let prompt = "After this process restart, repeat the remembered token only.";
    let turn = server.run_turn(thread, prompt, None).await?;
    if !turn.text().contains(CONTEXT_TOKEN) {
        return Err("Responses restart/resume context probe failed".to_owned());
    }
    Ok(())
}

pub(super) async fn probe_vision(codex: &Codex<'_>) -> Result<(), Failure> {
    let image = ProbeImage::random()?;
    let directory = tempfile::Builder::new()
        .prefix("gobby-endpoint-vision-")
        .tempdir()
        .map_err(io_text)?;
    let path = directory.path().join("probe.png");
    tokio::fs::write(&path, &image.png).await.map_err(io_text)?;

    let mut server = AppServer::start(codex).await?;
    let result = async {
        // Python's vision probe does not check the thread's provider.
        let thread = server.start_thread(codex, true, None).await?;
        server.run_turn(&thread, VISION_PROMPT, Some(&path)).await
    }
    .await;
    server.stop().await;
    image.check_reply("Responses", result?.text(), Some(codex.key()))
}

/// The id of the thread in an answer. With `provider`, the thread's provider must be that
/// endpoint's own; Python checks it for the tools probe's threads only, not for vision's.
fn checked_thread(
    result: &Json,
    provider: Option<&Codex<'_>>,
    phase: &str,
) -> Result<Json, Failure> {
    let empty = object([]);
    let thread = member(result, "thread").unwrap_or(&empty);
    if !matches!((result, thread), (Json::Object(_), Json::Object(_))) {
        return Err(format!(
            "Codex app-server answered {phase} without an object"
        ));
    }
    if let Some(codex) = provider {
        check_provider(thread, codex, phase)?;
    }
    Ok(member(thread, "id").cloned().unwrap_or_else(|| string("")))
}

fn check_provider(thread: &Json, codex: &Codex<'_>, phase: &str) -> Result<(), Failure> {
    let expected = string(provider_id(&codex.endpoint().name));
    let unnamed = string("openai");
    let actual = member(thread, "modelProvider").unwrap_or(&unnamed);
    if !py_eq(actual, &expected) {
        return Err(format!(
            "Responses {phase} returned modelProvider={}; expected {}",
            value_repr(&redacted(actual, codex.key())),
            value_repr(&expected)
        ));
    }
    Ok(())
}

/// What one turn's events said.
#[derive(Default)]
struct Turn {
    deltas: String,
    completed: String,
    tool_started: bool,
    tool_completed: bool,
}

impl Turn {
    fn text(&self) -> &str {
        match pystr::strip(&self.deltas) {
            "" => pystr::strip(&self.completed),
            text => text,
        }
    }

    /// Adds one event, and fails when it says that the turn failed. What the failure quotes
    /// hides `key`.
    fn observe(
        &mut self,
        method: &str,
        params: &Json,
        thread: &Json,
        key: &str,
    ) -> Result<(), Failure> {
        // Python spreads the parameters over the event's type.
        let kind = match member(params, "type") {
            Some(Json::Str(kind)) => kind,
            Some(_) => "",
            None => method,
        };
        let item = member(params, "item");
        let is_tool = match item.and_then(|item| member(item, "type")) {
            None | Some(Json::Null) => false,
            Some(Json::Str(kind)) => kind != "agentMessage" && kind != "reasoning",
            Some(_) => true,
        };
        self.tool_started |= is_tool && kind == "item/started";
        self.tool_completed |= is_tool && kind == "item/completed";
        match kind {
            "item/agentMessage/delta" => self.deltas += &event_text(params),
            "item/completed" => self.completed += &event_text(params),
            "thread/closed" if closes(params, thread) => {
                return Err(format!(
                    "Codex thread {} closed before turn completed",
                    shown_hiding(thread, key)
                ));
            }
            "turn/completed" | "turn/failed" => {
                let turn = member(params, "turn").filter(|turn| matches!(turn, Json::Object(_)));
                let payload = turn.unwrap_or(params);
                let error = [payload, params]
                    .into_iter()
                    .filter_map(|source| member(source, "error"))
                    .find(|error| truthy(error));
                if let Some(error) = error {
                    return Err(format!("Codex turn failed: {}", shown_hiding(error, key)));
                }
                if let Some(status) = text_member(payload, "status")
                    && ["error", "failed"].contains(&pystr::lower(status).as_str())
                {
                    return Err(format!("Codex turn failed with status {status}"));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// `codex_event_text`: the assistant's words in an event.
fn event_text(event: &Json) -> String {
    if let Some(delta) = text_member(event, "delta")
        && !delta.is_empty()
    {
        return delta.to_owned();
    }
    match member(event, "item").and_then(|item| member(item, "content")) {
        Some(Json::Str(content)) => content.clone(),
        Some(Json::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                let text = member(block, "text").filter(|text| truthy(text));
                match text.or_else(|| member(block, "delta")) {
                    Some(Json::Str(text)) => Some(text.as_str()),
                    _ => None,
                }
            })
            .collect(),
        _ => String::new(),
    }
}

/// Whether a `thread/closed` notification names `thread`.
fn closes(params: &Json, thread: &Json) -> bool {
    let named =
        text_member(params, "threadId").or_else(|| text_member(member(params, "thread")?, "id"));
    matches!(thread, Json::Str(thread) if named == Some(thread))
}

/// Whether a notification belongs to the turn, and then whether it ends it. Codex names the
/// turn in its answer, so `turn` is `None` for the notifications that came before it.
fn accepted(method: &str, params: &Json, thread: &Json, turn: Option<&Json>) -> Option<bool> {
    if !TURN_EVENTS.contains(&method) || !matches!(params, Json::Object(_)) {
        return None;
    }
    if method == "thread/closed" {
        return closes(params, thread).then_some(true);
    }
    let nested = member(params, "turn").filter(|turn| matches!(turn, Json::Object(_)));
    let named = |outer: &str, inner: &str| match (member(params, outer), nested) {
        (Some(Json::Str(_)), _) | (_, None) => member(params, outer),
        (_, Some(nested)) => member(nested, inner),
    };
    let is = |named: Option<&Json>, wanted: Option<&Json>| match named {
        None | Some(Json::Null) => true,
        Some(named) => wanted.is_some_and(|wanted| py_eq(named, wanted)),
    };
    let named_turn = named("turnId", "id");
    if !is(named("threadId", "threadId"), Some(thread)) || (turn.is_some() && !is(named_turn, turn))
    {
        return None;
    }
    Some(matches!(method, "turn/completed" | "turn/failed") && is(named_turn, turn))
}

/// One `codex app-server` process. Dropping it, as the chain's deadline does, interrupts the
/// turn that runs and then ends the process.
struct AppServer {
    connection: Connection,
    /// The thread and turn that an interrupt names while a turn runs.
    running: Option<(Json, Json)>,
}

impl AppServer {
    async fn start(codex: &Codex<'_>) -> Result<Self, Failure> {
        let home = codex.codex_home().await?;
        let failed = |detail: String| {
            let detail = redact(&detail, codex.key());
            format!("Failed to start Codex app-server: {detail}")
        };
        let program = codex
            .program()
            .ok_or_else(|| failed("Codex CLI not found in PATH".to_owned()))?;
        let mut command = Command::new(program);
        command.arg("app-server");
        for setting in codex.config_overrides() {
            command.args(["-c", &setting]);
        }
        let mut child = command
            .env_clear()
            .envs(codex.environment(Some(("CODEX_HOME", home))))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| failed(error.to_string()))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(failed("its pipes are missing".to_owned()));
        };
        let mut server = Self {
            connection: Connection::new(
                OwnedChild::single(child, STOP_GRACE, codex.cleanup().clone()),
                codex.key(),
                stdin,
                stdout,
                stderr,
            ),
            running: None,
        };
        if let Err(failure) = server.initialize().await {
            let detail = match server.connection.stderr_text().await {
                Some(stderr) => format!("{failure}; stderr: {stderr}"),
                None => failure,
            };
            server.stop().await;
            return Err(failed(detail));
        }
        Ok(server)
    }

    async fn initialize(&mut self) -> Result<(), Failure> {
        let client = object([
            ("name", string("gobby-daemon")),
            ("title", string("Gobby Daemon")),
            ("version", string("0.1.0")),
        ]);
        let params = object([("clientInfo", client)]);
        let answer = self.connection.call("initialize", params).await?;
        if !matches!(answer.result, Json::Object(_)) {
            return Err("Codex app-server answered initialize without an object".to_owned());
        }
        let notification = object([
            ("jsonrpc", string("2.0")),
            ("method", string("initialized")),
            ("params", object([])),
        ]);
        send(&self.connection.stdin, &notification).await
    }

    /// Starts a thread and returns the id from the answer, after checking the provider when
    /// `provider` is set.
    async fn start_thread(
        &mut self,
        codex: &Codex<'_>,
        ephemeral: bool,
        provider: Option<&Codex<'_>>,
    ) -> Result<Json, Failure> {
        let mut params = vec![
            ("model".to_owned(), string(codex.model())),
            ("approvalPolicy".to_owned(), string("never")),
            ("sandbox".to_owned(), string("read-only")),
        ];
        if ephemeral {
            params.push(("ephemeral".to_owned(), Json::Bool(true)));
        }
        let answer = self
            .connection
            .call("thread/start", Json::Object(params))
            .await?;
        checked_thread(&answer.result, provider, "thread start")
    }

    /// Runs one turn to its end. A process that exits during the turn never ends it, as in
    /// Python: the chain's deadline does.
    async fn run_turn(
        &mut self,
        thread: &Json,
        prompt: &str,
        image: Option<&Path>,
    ) -> Result<Turn, Failure> {
        let mut input = vec![object([("type", string("text")), ("text", string(prompt))])];
        input.extend(image.map(|path| {
            object([
                ("type", string("localImage")),
                ("path", string(path.to_string_lossy())),
            ])
        }));
        let params = object([("threadId", thread.clone()), ("input", Json::Array(input))]);
        let mut answer = self.connection.call("turn/start", params).await?;
        let empty = object([]);
        let started = member(&answer.result, "turn").unwrap_or(&empty);
        if !matches!(
            (&answer.result, started),
            (Json::Object(_), Json::Object(_))
        ) {
            return Err("Codex app-server answered turn/start without an object".to_owned());
        }
        let id = member(started, "id").filter(|id| truthy(id)).cloned();

        self.running = id.clone().map(|id| (thread.clone(), id));
        let result = collect(&mut answer, thread, id.as_ref(), &self.connection.key).await;
        self.running = None;
        result
    }

    async fn stop(&mut self) {
        self.connection.close().await;
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let Some((thread, turn)) = self.running.take() else {
            return;
        };
        // Without a runtime, dropping the connection kills the process.
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        let mut connection = self.connection.hand_over();
        let cleanup = connection.child.cleanup().clone();
        cleanup.register(runtime.spawn(async move {
            let params = object([("threadId", thread), ("turnId", turn)]);
            let interrupt = connection.call("turn/interrupt", params);
            if !matches!(
                tokio::time::timeout(INTERRUPT_TIMEOUT, interrupt).await,
                Ok(Ok(_))
            ) {
                tracing::warn!(
                    target: "gobby.runtime",
                    "Codex did not confirm that a turn was interrupted"
                );
            }
            connection.close().await;
        }));
    }
}

/// Reads a turn's events until one ends it, then the ones that already arrived.
async fn collect(
    answer: &mut Answer,
    thread: &Json,
    id: Option<&Json>,
    key: &str,
) -> Result<Turn, Failure> {
    let mut turn = Turn::default();
    let mut ended = false;
    let mut take = |message: &Json, id: Option<&Json>| {
        let Some(method) = text_member(message, "method") else {
            return Ok(false);
        };
        let empty = object([]);
        let params = member(message, "params").unwrap_or(&empty);
        let Some(ends) = accepted(method, params, thread, id) else {
            return Ok(false);
        };
        turn.observe(method, params, thread, key)?;
        Ok::<_, Failure>(ends)
    };
    for message in &answer.earlier {
        ended |= take(message, None)?;
    }
    while !ended {
        match answer.messages.recv().await {
            Some(Incoming::Message(message)) => ended = take(&message, id)?,
            Some(Incoming::Closed) => {}
            None => std::future::pending().await,
        }
    }
    while let Ok(incoming) = answer.messages.try_recv() {
        if let Incoming::Message(message) = incoming {
            take(&message, id)?;
        }
    }
    Ok(turn)
}

enum Incoming {
    /// A response or a notification.
    Message(Json),
    /// The process closed its stdout.
    Closed,
}

/// Where the reader puts what it reads. A message that nobody listens for is dropped.
#[derive(Default)]
struct Inbox {
    listener: Option<UnboundedSender<Incoming>>,
    closed: bool,
}

/// The result of a request, the notifications that came before it, and the ones after it.
struct Answer {
    result: Json,
    earlier: Vec<Json>,
    messages: UnboundedReceiver<Incoming>,
}

/// The tasks that read the process's pipes.
struct Readers {
    stdout: JoinHandle<()>,
    stderr: tokio::sync::Mutex<JoinHandle<()>>,
}

impl Drop for Readers {
    fn drop(&mut self) {
        self.stdout.abort();
        self.stderr.get_mut().abort();
    }
}

struct Connection {
    child: OwnedChild,
    /// The endpoint's key, which the process's errors may echo.
    key: String,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    inbox: Arc<Mutex<Inbox>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    readers: Arc<Readers>,
    last_id: u64,
}

impl Connection {
    fn new(
        child: OwnedChild,
        key: &str,
        stdin: ChildStdin,
        stdout: ChildStdout,
        stderr: ChildStderr,
    ) -> Self {
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let tail = Arc::new(Mutex::new(Vec::new()));
        let readers = Readers {
            stdout: tokio::spawn(read_messages(
                stdout,
                Arc::clone(&stdin),
                Arc::clone(&inbox),
            )),
            stderr: tokio::sync::Mutex::new(tokio::spawn(read_stderr(stderr, Arc::clone(&tail)))),
        };
        Self {
            child,
            key: key.to_owned(),
            stdin,
            inbox,
            stderr: tail,
            readers: Arc::new(readers),
            last_id: 0,
        }
    }

    /// Moves the process to a new owner.
    fn hand_over(&mut self) -> Self {
        Self {
            child: self.child.hand_over(),
            key: self.key.clone(),
            stdin: Arc::clone(&self.stdin),
            inbox: Arc::clone(&self.inbox),
            stderr: Arc::clone(&self.stderr),
            readers: Arc::clone(&self.readers),
            last_id: self.last_id,
        }
    }

    /// Sends a request and waits for its response. A response that does not come in time
    /// fails without words, as Python's `TimeoutError` does.
    async fn call(&mut self, method: &str, params: Json) -> Result<Answer, Failure> {
        let (sender, mut messages) = unbounded_channel();
        {
            let mut inbox = locked(&self.inbox);
            if inbox.closed {
                if self.child.has_exited() {
                    return Err("Codex app-server process is unavailable".to_owned());
                }
                // The receiver is held here, so the send cannot fail.
                let _ = sender.send(Incoming::Closed);
            }
            inbox.listener = Some(sender);
        }
        self.last_id += 1;
        let id = Json::Int(self.last_id.to_string());
        let request = object([
            ("jsonrpc", string("2.0")),
            ("method", string(method)),
            ("id", id.clone()),
            ("params", params),
        ]);
        let exchange = async {
            send(&self.stdin, &request).await?;
            let mut earlier = Vec::new();
            loop {
                let message = match messages.recv().await {
                    Some(Incoming::Message(message)) => message,
                    Some(Incoming::Closed) | None => {
                        // Python fails its requests when the process has exited.
                        let _ = self.child.wait().await;
                        return Err("Codex app-server process terminated".to_owned());
                    }
                };
                if member(&message, "method").is_some() {
                    earlier.push(message);
                } else if member(&message, "id").is_some_and(|found| py_eq(found, &id))
                    && let Some(result) = response(&message, &self.key)
                {
                    return result.map(|result| (result, earlier));
                }
            }
        };
        let (result, earlier) = tokio::time::timeout(REQUEST_TIMEOUT, exchange)
            .await
            .unwrap_or_else(|_| Err(String::new()))?;
        Ok(Answer {
            result,
            earlier,
            messages,
        })
    }

    /// The end of what the process wrote to stderr, with the key masked before the cut so
    /// no part of it survives.
    async fn stderr_text(&self) -> Option<String> {
        let mut reader = self.readers.stderr.lock().await;
        let _ = tokio::time::timeout(STDERR_GRACE, &mut *reader).await;
        let text = redact(&String::from_utf8_lossy(&locked(&self.stderr)), &self.key);
        let text = pystr::strip(&text);
        let extra = text.chars().count().saturating_sub(STDERR_CHARACTERS);
        match extra {
            0 => (!text.is_empty()).then(|| text.to_owned()),
            extra => Some(format!(
                "...{}",
                text.chars().skip(extra).collect::<String>()
            )),
        }
    }

    async fn close(&mut self) {
        self.child.stop().await;
    }
}

/// The result or error that a response carries. One whose error is no object answers
/// nothing, as in Python. The error hides `key`.
fn response(message: &Json, key: &str) -> Option<Result<Json, Failure>> {
    let Some(error) = member(message, "error") else {
        let result = member(message, "result").cloned();
        return Some(Ok(result.unwrap_or_else(|| object([]))));
    };
    let Json::Object(_) = error else {
        return None;
    };
    let said = |name: &str| {
        member(error, name).map_or_else(|| "None".to_owned(), |said| shown_hiding(said, key))
    };
    Some(Err(format!(
        "RPC error {}: {}",
        said("code"),
        said("message")
    )))
}

async fn send(stdin: &tokio::sync::Mutex<ChildStdin>, message: &Json) -> Result<(), Failure> {
    let line = json::dumps(message) + "\n";
    let mut stdin = stdin.lock().await;
    stdin.write_all(line.as_bytes()).await.map_err(io_text)?;
    stdin.flush().await.map_err(io_text)
}

/// Reads JSON-RPC lines until the process closes its stdout. A request from the process is
/// refused here, because the probes handle none.
async fn read_messages(
    stdout: ChildStdout,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    inbox: Arc<Mutex<Inbox>>,
) {
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        match stdout.read_until(b'\n', &mut line).await {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(target: "gobby.runtime", "read Codex app-server: {error}");
                break;
            }
        }
        let message = match json::parse(&line) {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!(target: "gobby.runtime", "Invalid JSON from app-server: {error}");
                continue;
            }
        };
        let (method, id) = (member(&message, "method"), member(&message, "id"));
        if let (Some(method), Some(id)) = (method, id) {
            let refusal = format!("No handler registered for {}", shown(method));
            let error = object([
                ("code", Json::Int("-32601".to_owned())),
                ("message", string(refusal)),
            ]);
            let answer = object([
                ("jsonrpc", string("2.0")),
                ("id", id.clone()),
                ("error", error),
            ]);
            if let Err(error) = send(&stdin, &answer).await {
                tracing::debug!(target: "gobby.runtime", "refuse a Codex request: {error}");
            }
        } else if method.is_some() || id.is_some() {
            deliver(&inbox, Incoming::Message(message));
        }
    }
    locked(&inbox).closed = true;
    deliver(&inbox, Incoming::Closed);
}

fn deliver(inbox: &Mutex<Inbox>, incoming: Incoming) {
    if let Some(listener) = &locked(inbox).listener {
        // A listener that is gone wants no more messages.
        let _ = listener.send(incoming);
    }
}

async fn read_stderr(mut stderr: ChildStderr, tail: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0; 4096];
    while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
        let mut tail = locked(&tail);
        tail.extend_from_slice(&chunk[..read]);
        let overflow = tail.len().saturating_sub(STDERR_BYTES);
        tail.drain(..overflow);
    }
}

/// No holder panics, and every state of these values is whole.
fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
