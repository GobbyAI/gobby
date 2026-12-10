//! The phase sequence over a scripted worker channel: the order of the five phases, how each
//! reply ends the sequence, and what reaches the startup-progress state and the log.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tracing::Level;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

use super::{WorkerStartError, initialize_phases};
use crate::lifecycle::worker_handshake::{
    ChannelError, ContentSteps, INIT_PHASES, WorkerCallError, WorkerChannel, WorkerSession,
    perform_initialize,
};
use crate::startup::progress::{StartupProgress, WORKER_PHASE_FAILED};

/// Text no public body may carry: a path, a user id, a credential, a key and a URL with userinfo
/// and query.
const SENTINELS: [&str; 5] = [
    "/Users/sentinel-home/.gobby/x",
    "sentinel-user-6f1c",
    "sentinel-pass-91ab",
    "qdrant-key-sentinel-7f3a",
    "postgresql://u:sentinel-pass-91ab@h/db?sslpassword=sentinel-query-3d",
];

/// A scripted worker. Each exchange pops the next reply, and every request is recorded. A request
/// past the script is answered as a lost reply, so a test counts it instead of panicking.
#[derive(Default)]
struct PhaseChannel {
    replies: VecDeque<Result<Vec<u8>, ChannelError>>,
    requests: Vec<Value>,
}

impl PhaseChannel {
    fn replying(replies: impl IntoIterator<Item = Result<Vec<u8>, ChannelError>>) -> Self {
        Self {
            replies: replies.into_iter().collect(),
            requests: Vec::new(),
        }
    }

    /// The `phase` of each request, in the order sent.
    fn phases(&self) -> Vec<String> {
        self.requests
            .iter()
            .map(|request| request["body"]["phase"].as_str().unwrap_or("").to_owned())
            .collect()
    }
}

impl WorkerChannel for PhaseChannel {
    async fn exchange(
        &mut self,
        request: &[u8],
        _reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        self.requests
            .push(serde_json::from_slice(request).unwrap_or(Value::Null));
        self.replies.pop_front().unwrap_or(Err(ChannelError))
    }
}

/// Records the level and message of every event.
#[derive(Clone, Default)]
struct Records(Arc<Mutex<Vec<(Level, String)>>>);

impl Records {
    fn warnings(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(level, _)| *level == Level::WARN)
            .map(|(_, message)| message.clone())
            .collect()
    }
}

/// The `message` field of one event.
#[derive(Default)]
struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Records {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut message = MessageOf::default();
        event.record(&mut message);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((*event.metadata().level(), message.0));
    }
}

/// A reply envelope for generation 7 and operation `7:<seq>`, with `payload` under `key`.
fn envelope(seq: usize, key: &str, payload: Value) -> Result<Vec<u8>, ChannelError> {
    Ok(json!({
        "protocol_version": 1,
        "generation": 7,
        "operation_id": format!("7:{seq}"),
        (key): payload,
    })
    .to_string()
    .into_bytes())
}

/// The phase sent as operation `seq`: the sequence sends one phase per operation, from 7:1.
fn phase_at(seq: usize) -> &'static str {
    INIT_PHASES[seq - 1]
}

/// A valid initialize result for operation `seq`.
fn result_at(seq: usize, status: &str, message: Value, error_type: Value) -> Value {
    let next_phase = match status {
        "ready" => json!(INIT_PHASES.get(seq)),
        _ => Value::Null,
    };
    json!({
        "phase": phase_at(seq),
        "status": status,
        "next_phase": next_phase,
        "message": message,
        "error_type": error_type,
    })
}

/// A `ready` reply to operation `seq`.
fn ready(seq: usize) -> Result<Vec<u8>, ChannelError> {
    envelope(
        seq,
        "result",
        result_at(seq, "ready", Value::Null, Value::Null),
    )
}

/// `ready` replies to operations `from..=to`.
fn readies(from: usize, to: usize) -> Vec<Result<Vec<u8>, ChannelError>> {
    (from..=to).map(ready).collect()
}

/// A `refused` reply to operation `seq` with `message`.
fn refused(seq: usize, message: &str) -> Result<Vec<u8>, ChannelError> {
    envelope(
        seq,
        "result",
        result_at(seq, "refused", json!(message), Value::Null),
    )
}

fn progress() -> StartupProgress {
    StartupProgress::with_clock(|| Duration::ZERO)
}

fn body_json(progress: &StartupProgress) -> Value {
    serde_json::from_slice(&progress.body()).unwrap_or(Value::Null)
}

/// Runs the sequence on a fresh generation-7 session.
async fn run(
    channel: &mut PhaseChannel,
    steps: ContentSteps,
    progress: &StartupProgress,
) -> Result<(), WorkerStartError> {
    let mut session = WorkerSession::new(7).expect("generation 7 is nonzero");
    initialize_phases(channel, &mut session, steps, progress).await
}

/// The exact bytes of one frozen response vector of `tests/contracts/worker_protocol.json`.
fn vector(name: &str) -> Vec<u8> {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/worker_protocol.json");
    let text = std::fs::read_to_string(&path).expect("the worker protocol corpus is readable");
    let corpus: Value = serde_json::from_str(&text).expect("the worker protocol corpus is JSON");
    let entry = corpus["versions"][0]["responses"]
        .as_array()
        .expect("responses is a list")
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("the corpus has no response named {name}"));
    entry["response_bytes"]
        .as_str()
        .expect("response bytes are text")
        .as_bytes()
        .to_vec()
}

/// The five frozen vectors, each with the operation it answers.
const VECTORS: [(&str, usize); 5] = [
    ("ready with next phase", 1),
    ("refused", 2),
    ("failed", 3),
    ("worker_unusable", 4),
    ("ready on last phase", 5),
];

/// Names a sequence outcome, so a table can compare it.
fn describe(result: &Result<(), WorkerStartError>, progress: &StartupProgress) -> String {
    match result {
        Ok(()) if body_json(progress)["done"] == json!(true) => "finish".to_owned(),
        Ok(()) => "ok without finish".to_owned(),
        Err(WorkerStartError::PhaseRefused { phase, message }) => {
            format!("PhaseRefused {phase}: {message}")
        }
        Err(WorkerStartError::PhaseFailed {
            phase,
            message,
            error_type,
        }) => format!("PhaseFailed {phase} ({error_type}): {message}"),
        Err(WorkerStartError::Initialize(WorkerCallError::Refused(body))) => {
            format!("Initialize refused {}", body.code)
        }
        Err(other) => format!("{other:?}"),
    }
}

#[tokio::test]
async fn phases_run_in_declaration_order_and_finish_progress() {
    let mut channel = PhaseChannel::replying(readies(1, 5));
    let progress = progress();
    let result = run(&mut channel, ContentSteps::ALL, &progress).await;
    assert_eq!(
        channel.phases(),
        INIT_PHASES,
        "the five phases are sent in declaration order, config_runtime before runtime_services"
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        body_json(&progress)["done"],
        json!(true),
        "a ready runtime_services finishes the start"
    );
}

#[tokio::test]
async fn refused_content_refusal_sends_no_startup_content() {
    let mut replies = readies(1, 1);
    replies.push(refused(2, "bundled content is refused"));
    replies.extend(readies(3, 5));
    let mut channel = PhaseChannel::replying(replies);
    let result = run(&mut channel, ContentSteps::ALL, &progress()).await;
    assert!(
        matches!(
            &result,
            Err(WorkerStartError::PhaseRefused {
                phase: "content_refusal",
                ..
            })
        ),
        "a refused content_refusal is a phase refusal: {result:?}"
    );
    assert!(
        !channel
            .phases()
            .iter()
            .any(|phase| phase == "startup_content"),
        "startup_content is never sent after a content refusal: {:?}",
        channel.phases()
    );
}

#[tokio::test]
async fn refused_phase_is_phase_refused_with_its_phase_and_message() {
    let mut replies = readies(1, 2);
    replies.push(refused(3, "m"));
    replies.extend(readies(4, 5));
    let mut channel = PhaseChannel::replying(replies);
    let result = run(&mut channel, ContentSteps::ALL, &progress()).await;
    match &result {
        Err(WorkerStartError::PhaseRefused { phase, message }) => {
            assert_eq!((*phase, message.as_str()), ("startup_content", "m"));
        }
        other => panic!("expected PhaseRefused at startup_content, got {other:?}"),
    }
    assert_eq!(
        channel.requests.len(),
        3,
        "no phase is sent after a refusal"
    );
}

#[tokio::test]
async fn config_runtime_build_root_refusal_is_a_start_refusal() {
    let message = "agent build root does not exist or is not a directory: /Volumes/builds";
    let mut replies = readies(1, 3);
    replies.push(refused(4, message));
    replies.extend(readies(5, 5));
    let mut channel = PhaseChannel::replying(replies);
    let result = run(&mut channel, ContentSteps::ALL, &progress()).await;
    assert_eq!(
        describe(&result, &progress()),
        format!("PhaseRefused config_runtime: {message}"),
        "a build-root refusal at config_runtime is a start refusal"
    );
}

#[tokio::test]
async fn failed_phase_records_only_the_fixed_error() {
    let sentinel_text = SENTINELS.join(" ");
    let mut replies = readies(1, 3);
    replies.push(envelope(
        4,
        "result",
        result_at(4, "failed", json!(sentinel_text), json!(sentinel_text)),
    ));
    let mut channel = PhaseChannel::replying(replies);
    let progress = progress();
    let records = Records::default();
    let result = {
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        run(&mut channel, ContentSteps::ALL, &progress).await
    };
    assert!(
        matches!(
            &result,
            Err(WorkerStartError::PhaseFailed {
                phase: "config_runtime",
                ..
            })
        ),
        "a failed config_runtime is a failed phase: {result:?}"
    );
    let body = body_json(&progress);
    assert_eq!(
        body["errors"],
        json!([{"subsystem": "config_runtime", "error": WORKER_PHASE_FAILED}]),
        "the row records the phase and the fixed text only"
    );
    assert_eq!(body["done"], json!(false), "a failed phase never finishes");
    let text = String::from_utf8_lossy(&progress.body()).into_owned();
    for sentinel in SENTINELS {
        assert!(
            !text.contains(sentinel),
            "the body holds {sentinel}: {text}"
        );
    }
    let warnings = records.warnings();
    for sentinel in SENTINELS {
        assert!(
            warnings.iter().any(|message| message.contains(sentinel)),
            "no warning holds {sentinel}: {warnings:?}"
        );
    }
}

#[tokio::test]
async fn lost_reply_is_initialize_unknown() {
    let mut replies = readies(1, 1);
    replies.push(Err(ChannelError));
    replies.extend(readies(3, 5));
    let mut channel = PhaseChannel::replying(replies);
    let result = run(&mut channel, ContentSteps::ALL, &progress()).await;
    assert!(
        matches!(
            &result,
            Err(WorkerStartError::Initialize(WorkerCallError::Unknown(_)))
        ),
        "a lost reply is an unknown initialize outcome: {result:?}"
    );
    assert_eq!(
        channel.requests.len(),
        2,
        "no phase is sent after a lost reply"
    );
}

#[tokio::test]
async fn refused_error_body_is_initialize_refused() {
    let mut replies = readies(1, 1);
    replies.push(envelope(
        2,
        "error",
        json!({"code": "phase_out_of_order", "message": "phase is not the next phase"}),
    ));
    let mut channel = PhaseChannel::replying(replies);
    let result = run(&mut channel, ContentSteps::ALL, &progress()).await;
    assert_eq!(
        describe(&result, &progress()),
        "Initialize refused phase_out_of_order",
        "an error from initialize's set is an initialize refusal"
    );
}

#[tokio::test]
async fn install_dir_is_kept_from_the_first_reply() {
    let mut first = result_at(1, "ready", Value::Null, Value::Null);
    first["install_dir"] = json!("/opt/gobby-install");
    let mut replies = vec![envelope(1, "result", first)];
    replies.extend(readies(2, 5));
    let mut channel = PhaseChannel::replying(replies);
    let progress = progress();
    let result = run(&mut channel, ContentSteps::ALL, &progress).await;
    assert_eq!(
        progress.install_dir().as_deref(),
        Some("/opt/gobby-install"),
        "the handle keeps the first reply's install_dir: {result:?}"
    );
}

#[tokio::test]
async fn content_steps_reach_the_startup_content_request() {
    let mut channel = PhaseChannel::replying(readies(1, 5));
    let steps = ContentSteps {
        check_bundled_content: true,
        sync_bundled: false,
        import_landed: true,
    };
    let result = run(&mut channel, steps, &progress()).await;
    assert_eq!(
        channel
            .requests
            .get(2)
            .map(|request| request["body"].to_string()),
        Some(r#"{"phase":"startup_content","sync_bundled":false}"#.to_owned()),
        "the third request carries the false member: {result:?}"
    );
}

#[tokio::test]
async fn frozen_response_vectors_drive_the_sequence() {
    let expected = [
        ("ready with next phase", "finish", 5),
        (
            "refused",
            "PhaseRefused content_refusal: bundled content is refused",
            2,
        ),
        (
            "failed",
            "PhaseFailed startup_content (RuntimeError): boom",
            3,
        ),
        ("worker_unusable", "Initialize refused worker_unusable", 4),
        ("ready on last phase", "finish", 5),
    ];
    let mut mismatches = Vec::new();
    for ((name, seq), (_, action, sent)) in VECTORS.into_iter().zip(expected) {
        let mut replies = readies(1, seq - 1);
        replies.push(Ok(vector(name)));
        replies.extend(readies(seq + 1, 5));
        let mut channel = PhaseChannel::replying(replies);
        let progress = progress();
        let result = run(&mut channel, ContentSteps::ALL, &progress).await;
        let observed = (describe(&result, &progress), channel.requests.len());
        if observed != (action.to_owned(), sent) {
            mismatches.push(format!(
                "{name}: expected {action} after {sent} requests, observed {observed:?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "frozen vector mismatches:\n{}",
        mismatches.join("\n")
    );
}

#[tokio::test]
async fn frozen_response_vectors_decode_to_their_outcomes() {
    let expected = ["ready", "refused", "failed", "worker_unusable", "ready"];
    for ((name, seq), outcome) in VECTORS.into_iter().zip(expected) {
        let mut replies = readies(1, seq - 1);
        replies.push(Ok(vector(name)));
        let mut channel = PhaseChannel::replying(replies);
        let mut session = WorkerSession::new(7).expect("generation 7 is nonzero");
        for earlier in 1..seq {
            let reply = perform_initialize(
                &mut channel,
                &mut session,
                phase_at(earlier),
                ContentSteps::ALL,
            )
            .await
            .expect("a scripted ready reply decodes");
            assert_eq!(reply.status, "ready", "{name}: operation {earlier}");
        }
        let observed =
            match perform_initialize(&mut channel, &mut session, phase_at(seq), ContentSteps::ALL)
                .await
            {
                Ok(reply) => reply.status,
                Err(WorkerCallError::Refused(body)) => body.code,
                Err(other) => format!("{other:?}"),
            };
        assert_eq!(observed, outcome, "{name} decodes to its outcome");
    }
}
