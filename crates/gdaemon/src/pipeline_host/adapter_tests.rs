use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::webhook_transport::{Resolution, Resolver, WebhookResponse};
use gobby_pipelines::executions::{ExecutionStatus, PipelineExecution};
use gobby_pipelines::executor::PipelineEvents;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use super::events::PipelineEventHost;
use super::webhooks::PreparedWebhook;
use crate::websocket::broker::{Batch, BroadcastBroker, ConnectionId};
use crate::websocket::subscriptions::EntryMode;

const EXECUTION_ID: Uuid = Uuid::from_u128(0x00000000000040008000000000000001);

#[derive(Debug)]
struct SubscriberGone;

fn corpus() -> Value {
    serde_json::from_str(include_str!(
        "../../../../tests/contracts/pipeline_execution/webhooks.json"
    ))
    .expect("valid Python corpus")
}

fn subscribe_to_pipeline_events(
    broker: &BroadcastBroker,
    id: ConnectionId,
) -> (
    crate::websocket::broker::Registration,
    tokio::sync::mpsc::UnboundedReceiver<Message>,
) {
    let (sender, receive) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let sink = futures_util::sink::unfold(sender, |sender, message| async move {
        sender.send(message).map_err(|_| SubscriberGone)?;
        Ok::<_, SubscriberGone>(sender)
    });
    let registration = broker
        .register(id, EntryMode::Browser, false, Box::pin(sink), || {})
        .expect("register pipeline event receiver");
    broker.add_subscriptions(registration.id(), vec!["pipeline_event".into()]);
    (registration, receive)
}

#[tokio::test]
async fn pipeline_events_require_verified_recipient_authority() {
    let broker = BroadcastBroker::default();
    let (registration, mut receive) = subscribe_to_pipeline_events(&broker, ConnectionId::new(1));
    let host = PipelineEventHost::new(broker.clone());
    let _ = host
        .emit("pipeline_started", EXECUTION_ID, serde_json::Map::new())
        .await;

    // A direct reply follows all prior queued frames for this connection.
    // It proves the receiver is alive and distinguishes silence from queue failure.
    let marker = "fixture barrier";
    broker.reply(
        &registration,
        Batch::text(marker.into()).expect("small fixture marker"),
    );
    let received = tokio::time::timeout(Duration::from_secs(1), receive.recv())
        .await
        .expect("direct reply arrives")
        .expect("receiver stays open");
    assert_eq!(received, Message::Text(marker.into()));
}

#[tokio::test]
async fn pipeline_events_match_the_recorded_frames_in_subscription_order() {
    let broker = BroadcastBroker::default();
    let (_registration, mut receive) = subscribe_to_pipeline_events(&broker, ConnectionId::new(1));
    let host = PipelineEventHost::new(broker);
    let frames = corpus();
    let frames = frames["events"].as_array().expect("recorded event frames");
    for expected in frames {
        let mut payload = expected.as_object().expect("recorded event object").clone();
        for envelope in ["type", "event", "execution_id", "timestamp"] {
            payload.remove(envelope);
        }
        host.emit(
            expected["event"].as_str().expect("recorded event name"),
            EXECUTION_ID,
            payload,
        )
        .await
        .expect("publish pipeline event");
    }
    for expected in frames {
        let received = tokio::time::timeout(Duration::from_secs(1), receive.recv())
            .await
            .expect("event arrives before deadline")
            .expect("channel stays open");
        let Message::Text(frame) = received else {
            panic!("expected a text frame");
        };
        let mut frame: Value = serde_json::from_str(frame.as_str()).expect("JSON frame");
        let timestamp =
            chrono::DateTime::parse_from_rfc3339(frame["timestamp"].as_str().expect("timestamp"))
                .expect("RFC 3339 timestamp");
        assert_eq!(timestamp.offset().local_minus_utc(), 0);
        frame["timestamp"] = json!("UTC");
        assert_eq!(&frame, expected);
    }
}

fn execution() -> PipelineExecution {
    let at = "2026-01-02T03:04:05Z"
        .parse()
        .expect("fixture UTC timestamp");
    PipelineExecution {
        id: EXECUTION_ID,
        pipeline_name: "synthetic-webhook".into(),
        project_id: Uuid::nil(),
        status: ExecutionStatus::Running,
        inputs_json: None,
        outputs_json: None,
        created_at: at,
        updated_at: at,
        completed_at: None,
        resume_token: None,
        session_id: None,
        parent_execution_id: None,
        continuation_prompt: None,
        definition_json: None,
        review_json: None,
        failure_error: None,
    }
}

fn definition() -> Value {
    json!({
        "webhooks": {
            "on_approval_pending": {
                "url": "http://127.0.0.1:8080/approval",
                "headers": {"X-Fixture": "${PIPELINE_FIXTURE_VALUE}"}
            },
            "on_complete": {"url": "http://127.0.0.1:8080/complete", "method": "PUT"},
            "on_failure": {"url": "http://127.0.0.1:8080/failure", "method": "PATCH"}
        }
    })
}

#[test]
fn pipeline_webhooks_match_the_recorded_requests() {
    let mut run = execution();
    let definition = definition();
    let approval = PreparedWebhook::approval_pending(
        "http://localhost:60887",
        &run,
        &definition,
        "gate",
        "synthetic-token",
        "Wait",
    )
    .expect("approval webhook");
    run.status = ExecutionStatus::Completed;
    run.outputs_json = Some(json!({"result": "synthetic"}));
    let completion = PreparedWebhook::completed(&run, &definition).expect("completion webhook");
    run.outputs_json = Some(json!("legacy-output"));
    let legacy = PreparedWebhook::completed(&run, &definition).expect("legacy outputs webhook");
    run.outputs_json = None;
    let no_outputs = PreparedWebhook::completed(&run, &definition).expect("empty outputs webhook");
    run.status = ExecutionStatus::Failed;
    let failure =
        PreparedWebhook::failed(&run, &definition, "synthetic failure").expect("failure webhook");

    let requests: Vec<_> = [approval, completion, legacy, no_outputs, failure]
        .iter()
        .map(|request| {
            let path = request
                .url
                .strip_prefix("http://127.0.0.1:8080")
                .expect("fixture receiver URL");
            json!({
                "method": request.method,
                "path": path,
                "fixture_header": request.headers.get("x-fixture"),
                "payload": request.payload,
            })
        })
        .collect();
    assert_eq!(json!(requests), corpus()["delivery"]);
}

#[test]
fn absent_webhook_is_ignored_and_completed_at_is_canonical_utc() {
    let mut run = execution();
    let missing = json!({"webhooks": {}});
    assert!(PreparedWebhook::completed(&run, &missing).is_none());
    assert!(PreparedWebhook::failed(&run, &missing, "unused").is_none());
    assert!(
        PreparedWebhook::approval_pending("http://localhost", &run, &missing, "gate", "x", "wait")
            .is_none()
    );
    run.status = ExecutionStatus::Completed;
    run.completed_at = Some(run.updated_at);
    let completion = PreparedWebhook::completed(&run, &definition()).expect("completion webhook");
    assert_eq!(completion.payload["completed_at"], "2026-01-02T03:04:05Z");
}

struct LoopbackDns;

impl Resolver for LoopbackDns {
    fn resolve<'a>(&'a self, _host: &'a str, port: u16) -> Resolution<'a> {
        Box::pin(async move { Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]) })
    }
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("capture log").write(input)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture_tracing<T>(future: impl Future<Output = T>) -> io::Result<(T, String)> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || LogWriter(Arc::clone(&sink)))
        .finish();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = tracing::subscriber::with_default(subscriber, || runtime.block_on(future));
    let captured = log.lock().expect("captured tracing");
    Ok((result, String::from_utf8_lossy(&captured).into_owned()))
}

#[test]
fn rejects_private_webhook_before_connecting_and_keeps_diagnostics_value_free() -> io::Result<()> {
    let (attempts, log) = capture_tracing(async {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut request = PreparedWebhook {
            url: format!(
                "http://receiver.example.test:{}/synthetic-private-path",
                listener.local_addr()?.port()
            ),
            method: "POST".into(),
            headers: [("x-notify".into(), "synthetic-private-header".into())].into(),
            payload: json!({
                "value": "synthetic-private-body",
                "token": "synthetic-approval-token",
                "approve_url": "https://approval.example.test/approve/synthetic-approval-token",
                "reject_url": "https://approval.example.test/reject/synthetic-approval-token",
            }),
        };
        let named = request.deliver(&LoopbackDns).await;
        request.url = format!("http://{}/synthetic-private-path", listener.local_addr()?);
        let literal = request.deliver(&LoopbackDns).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        Ok::<_, io::Error>([named, literal])
    })?;
    assert_eq!(attempts?, [Err("pipeline webhook target refused"); 2]);
    assert!(log.contains("pipeline webhook target refused"));
    for protected in [
        "receiver.example.test",
        "synthetic-private-path",
        "synthetic-private-header",
        "synthetic-private-body",
        "synthetic-approval-token",
        "approval.example.test",
    ] {
        assert!(!log.contains(protected));
    }
    Ok(())
}

#[test]
fn recorded_redirects_and_failure_return_only_the_fixed_error_class() -> io::Result<()> {
    // gobby-core's pinned_failover_and_no_redirect_or_environment_proxy receives
    // a real 302 from its local fake and proves there is no second HTTP request.
    let recorded = corpus();
    let refusals = recorded["redirects_and_failure"].as_array().unwrap();
    let (results, log) = capture_tracing(async {
        refusals
            .iter()
            .map(|case| {
                PreparedWebhook::delivery_result(Ok(WebhookResponse {
                    status: u16::try_from(case["status"].as_u64().unwrap()).unwrap(),
                    body: b"synthetic-private-response".to_vec(),
                }))
            })
            .collect::<Vec<_>>()
    })?;
    assert_eq!(results, vec![Err("pipeline webhook HTTP failure"); 6]);
    assert!(log.contains("pipeline webhook HTTP failure"));
    assert!(!log.contains("synthetic-private-response"));
    Ok(())
}

#[cfg(unix)]
mod child {
    use std::io;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;
    use std::time::Duration;

    use gobby_pipelines::executor::{
        ChildEnvironment, ChildWorkingDirectory, CommandRunner, ExecOutcome, ExecRequest,
    };
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    use super::{super::exec::PipelineCommandRunner, capture_tracing};

    fn request(argv: Vec<String>, timeout_seconds: f64) -> ExecRequest {
        ExecRequest {
            argv,
            timeout_seconds,
            environment: ChildEnvironment::Inherit,
            working_directory: ChildWorkingDirectory::Inherit,
        }
    }

    #[tokio::test]
    async fn child_receives_only_supplied_safe_variables() {
        let runner = PipelineCommandRunner::new(
            [
                ("PIPELINE_FIXTURE", "visible"),
                ("SYNTHETIC_TOKEN", "hidden"),
                ("SYNTHETIC_API_KEY", "hidden"),
                ("GOBBY_AGENT_API_TOKEN", "hidden"),
                ("DATABASE_URL", "hidden"),
                ("GCODE_DATABASE_URL", "hidden"),
                ("GOBBY_POSTGRES_DSN", "hidden"),
            ]
            .map(|(key, value)| (key.into(), value.into()))
            .into(),
        );
        let result = runner.run(request(vec!["/usr/bin/env".into()], 2.0)).await;
        let ExecOutcome::Exited {
            code: 0,
            stdout,
            stderr,
        } = result
        else {
            panic!("env did not exit successfully: {result:?}");
        };
        assert_eq!(stdout, b"PIPELINE_FIXTURE=visible\n");
        assert!(stderr.is_empty());
    }

    #[test]
    fn spawn_error_and_tracing_omit_the_command_and_environment() -> io::Result<()> {
        let runner =
            PipelineCommandRunner::new(vec![("FIXTURE".into(), "synthetic-env-value".into())]);
        let (result, log) = capture_tracing(runner.run(request(
            vec![
                "/nonexistent/synthetic-command-text".into(),
                "synthetic-command-argument".into(),
            ],
            1.0,
        )))?;
        let ExecOutcome::SpawnFailed(error) = result else {
            panic!("nonexistent program did not return a spawn error: {result:?}");
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(error.raw_os_error(), None);
        let reported = format!("{error}: {log}");
        for protected in [
            "synthetic-command-text",
            "synthetic-command-argument",
            "synthetic-env-value",
        ] {
            assert!(!reported.contains(protected));
        }
        Ok(())
    }

    fn stubborn_child(receiver: &TcpListener, timeout: f64) -> io::Result<ExecRequest> {
        let python = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
        Ok(request(
            vec![
                python.display().to_string(),
                "-c".into(),
                r#"import os, signal, socket, sys
signal.signal(signal.SIGTERM, signal.SIG_IGN)
with socket.create_connection(("127.0.0.1", int(sys.argv[1]))) as witness:
    child = os.fork()
    signal.alarm(8)
    if child == 0:
        witness.sendall(b"r")
        while True:
            signal.pause()
    os.waitpid(child, 0)
"#
                .into(),
                receiver.local_addr()?.port().to_string(),
            ],
            timeout,
        ))
    }

    async fn wait_ready(receiver: &TcpListener) -> io::Result<TcpStream> {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut witness, _) = receiver.accept().await?;
            assert_eq!(witness.read_u8().await?, b'r');
            Ok(witness)
        })
        .await
        .expect("child started before cleanup")
    }

    async fn assert_group_ended(mut witness: TcpStream) -> io::Result<()> {
        // Both the leader and descendant hold the socket. EOF proves both closed it.
        let mut remainder = [0];
        let read = tokio::time::timeout(Duration::from_secs(3), witness.read(&mut remainder))
            .await
            .expect("process group ended before the deadline")?;
        assert_eq!(read, 0);
        Ok(())
    }

    #[tokio::test]
    async fn timeout_ends_the_process_group_even_when_term_is_ignored() -> io::Result<()> {
        let receiver = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let runner = PipelineCommandRunner::new(Vec::new());
        let (result, witness) = tokio::join!(
            runner.run(stubborn_child(&receiver, 1.5)?),
            wait_ready(&receiver)
        );
        assert!(matches!(result, ExecOutcome::TimedOut));
        assert_group_ended(witness?).await
    }

    #[tokio::test]
    async fn cancelling_the_run_ends_the_group_when_term_is_ignored() -> io::Result<()> {
        let receiver = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let request = stubborn_child(&receiver, 10.0)?;
        let running =
            tokio::spawn(async move { PipelineCommandRunner::new(Vec::new()).run(request).await });
        let witness = wait_ready(&receiver).await?;
        running.abort();
        assert!(running.await.expect_err("run was cancelled").is_cancelled());
        assert_group_ended(witness).await
    }
}
