//! #26001: the node names the loaded model of a model server on its own machine.
use super::codex_prompt_tests::{
    clear_runs, codex_launch, command, no_workspace, wait_for_requests,
};
use super::*;
use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use gobby_ai::llm::endpoint_prepare::{
    MODEL_NAME, ModelLookup, NOTHING_LOADED, REJECTED, UNREACHABLE,
};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinSet;

const KEY: &str = "synthetic-lookup-key";
const WAIT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

/// A request's method and path, and its Authorization value.
type Seen = (String, Option<String>);

/// A model server on a free loopback port that gives every request the same answer.
struct ModelServer {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// Ends the server when it is dropped.
    _tasks: JoinSet<()>,
}

impl ModelServer {
    async fn start(
        status: StatusCode,
        location: Option<String>,
        body: Value,
        gate: Option<Arc<Gate>>,
    ) -> Result<Self> {
        let location = location.as_deref().map(HeaderValue::from_str).transpose()?;
        let seen: Arc<Mutex<Vec<_>>> = Arc::default();
        let log = Arc::clone(&seen);
        let app = Router::new().fallback(move |request: Request| {
            let key = request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let line = format!("{} {}", request.method(), request.uri().path());
            log.lock().unwrap().push((line, key));
            let (location, body, gate) = (location.clone(), body.to_string(), gate.clone());
            async move {
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
                let mut response = (status, body).into_response();
                if let Some(location) = location {
                    response.headers_mut().insert(header::LOCATION, location);
                }
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, app).await.expect("a model server") });
        Ok(Self {
            port,
            seen,
            _tasks: tasks,
        })
    }

    async fn ollama(loaded: &[&str]) -> Result<Self> {
        Self::start(StatusCode::OK, None, running(loaded), None).await
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

/// Ollama's list of loaded models.
fn running(loaded: &[&str]) -> Value {
    let models: Vec<_> = loaded.iter().map(|name| json!({"model": name})).collect();
    json!({"models": models})
}

async fn claude_launch() -> Result<LaunchFixture> {
    let mut launch = LaunchFixture::new().await?;
    launch.payload.workspace = no_workspace();
    clear_runs(&launch).await?;
    Ok(launch)
}

fn look_up(launch: &mut LaunchFixture, protocol: &str, api_base: String, key: Option<&str>) {
    launch.payload.model = Some("auto".into());
    launch.payload.model_lookup = Some(ModelLookup {
        protocol: protocol.into(),
        api_base,
        api_key: key.map(str::to_owned),
    });
}

async fn spawn(launch: &LaunchFixture) -> Result<Value> {
    let frame = command("agent.spawn", "lookup", json!(launch.payload));
    let context = Arc::new(launch.context.clone());
    let answer = commands::dispatch(launch.agents.clone(), context, frame);
    tokio::time::timeout(WAIT, answer)
        .await
        .context("the spawn has no answer")
}

fn error(reply: &Value, code: &str) {
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], code);
    assert_eq!(reply["error"]["stage"], "none");
    assert!(!reply.to_string().contains(KEY));
}

/// Nothing was recorded and nothing was started.
async fn unlaunched(launch: &LaunchFixture) {
    assert!(launch.agents.state.lock().await.runs.is_empty());
    let requests = launch.host.requests();
    assert!(requests.iter().all(|request| request["method"] != "spawn"));
}

/// The accepted launch's provider arguments.
async fn provider_arguments(launch: &LaunchFixture, model: &str) -> Result<Vec<String>> {
    let reply = spawn(launch).await?;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"], json!({"accepted": true, "model": model}));
    wait_for_requests(&launch.host, "spawn", 1).await?;
    let requests = launch.host.requests();
    let request = requests.iter().find(|request| request["method"] == "spawn");
    let argv: Vec<String> = serde_json::from_value(request.context("a spawn")?["argv"].clone())?;
    let separator = argv.iter().position(|arg| arg == "--");
    Ok(argv[separator.context("the sandbox separator")?..].to_vec())
}

fn has_pair(arguments: &[String], flag: &str, value: &str) -> bool {
    arguments
        .windows(2)
        .any(|pair| pair[0] == flag && pair[1] == value)
}

#[tokio::test]
async fn a_found_model_reaches_the_answer_and_the_command_line() -> Result<()> {
    let server = ModelServer::ollama(&["found/one:latest"]).await?;
    let mut claude = claude_launch().await?;
    let base = format!("http://localhost:{}", server.port);
    look_up(&mut claude, "ollama", base, None);
    let arguments = provider_arguments(&claude, "found/one:latest").await?;
    assert!(has_pair(&arguments, "--model", "found/one:latest"));
    assert!(!has_pair(&arguments, "--model", "auto"));
    assert_eq!(server.requests(), [("GET /api/ps".to_owned(), None)]);

    // The quotes of a name stay part of the name.
    let name = r#"found "two""#;
    let catalogue = json!({"models": [{"key": name, "loaded_instances": [{"id": name}]}]});
    let server = ModelServer::start(StatusCode::OK, None, catalogue, None).await?;
    let mut codex = codex_launch().await?;
    let base = format!("http://127.0.0.1:{}/v1", server.port);
    look_up(&mut codex, "lmstudio", base, Some(KEY));
    let arguments = provider_arguments(&codex, name).await?;
    assert!(has_pair(&arguments, "-c", r#"model="found \"two\"""#));
    assert!(has_pair(&arguments, "--model", name));
    assert!(!has_pair(&arguments, "--model", "auto"));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "GET /api/v1/models");
    assert!(requests[0].1 == Some(format!("Bearer {KEY}")));
    Ok(())
}

#[tokio::test]
async fn a_lookup_without_a_usable_model_records_and_starts_nothing() -> Result<()> {
    let mut launch = claude_launch().await?;
    let target = ModelServer::ollama(&["redirected"]).await?;
    let location = format!("http://127.0.0.1:{}/api/ps", target.port);
    let empty = ModelServer::ollama(&[]).await?;
    let option = ModelServer::ollama(&["--config"]).await?;
    let moved = StatusCode::TEMPORARY_REDIRECT;
    let redirect = ModelServer::start(moved, Some(location), json!({}), None).await?;
    let closed = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    // A valid list of more than 8 MiB.
    let mut list = running(&["found"]);
    list["filler"] = json!("x".repeat(9 * 1024 * 1024));
    let huge = ModelServer::start(StatusCode::OK, None, list, None).await?;
    for (port, text) in [
        (huge.port, UNREACHABLE),
        (empty.port, NOTHING_LOADED),
        (option.port, MODEL_NAME),
        (redirect.port, REJECTED),
        (closed, UNREACHABLE),
    ] {
        let base = format!("http://127.0.0.1:{port}");
        look_up(&mut launch, "ollama", base, None);
        let reply = spawn(&launch).await?;
        error(&reply, "model_unavailable");
        assert_eq!(reply["error"]["message"], text);
        unlaunched(&launch).await;
    }
    assert!(target.requests().is_empty(), "the redirect is followed");
    Ok(())
}

/// The endpoint's key does not leave the node for a launch that it refuses anyway.
#[tokio::test]
async fn a_launch_with_a_refused_variable_asks_no_model_server() -> Result<()> {
    let server = ModelServer::ollama(&["found"]).await?;
    for (mut launch, name, value) in [
        (claude_launch().await?, "FIXTURE_VARIABLE", "fixture"),
        (codex_launch().await?, "FIXTURE_VARIABLE", "fixture"),
        (
            codex_launch().await?,
            "GOBBY_CODEX_ENDPOINT_API_KEY",
            "a\0b",
        ),
    ] {
        let base = format!("http://127.0.0.1:{}", server.port);
        look_up(&mut launch, "ollama", base, Some(KEY));
        launch.payload.extra_env = [(name.to_owned(), value.to_owned())].into();
        let reply = spawn(&launch).await?;
        error(&reply, "invalid_payload");
        assert_eq!(
            reply["error"]["message"],
            format!("Node launch disallows extra_env key \"{name}\"")
        );
        unlaunched(&launch).await;
    }
    assert!(server.requests().is_empty(), "the server is asked");
    Ok(())
}

/// A node looks only at its own machine, whatever the hub sends.
#[tokio::test]
async fn a_lookup_at_another_address_is_refused_unasked() -> Result<()> {
    let mut launch = claude_launch().await?;
    let server = ModelServer::ollama(&["found"]).await?;
    let port = server.port;
    for base in [
        format!("http://192.0.2.1:{port}"),
        format!("http://127.0.0.1.example.test:{port}"),
        format!("http://127.0.0.1:{port}@192.0.2.1:{port}"),
    ] {
        look_up(&mut launch, "lmstudio", base, Some(KEY));
        error(&spawn(&launch).await?, "invalid_payload");
        unlaunched(&launch).await;
    }
    assert!(server.requests().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_cancel_during_the_lookup_starts_nothing() -> Result<()> {
    let gate = Arc::new(Gate::default());
    let held = Some(Arc::clone(&gate));
    let server = ModelServer::start(StatusCode::OK, None, running(&["found"]), held).await?;
    let mut launch = claude_launch().await?;
    let base = format!("http://127.0.0.1:{}", server.port);
    look_up(&mut launch, "ollama", base, None);
    let cancel = async {
        tokio::time::timeout(WAIT, gate.entered.notified())
            .await
            .context("the model server is not asked")?;
        let payload = json!({"run_id": launch.payload.run_id, "signal": "TERM"});
        let frame = command("agent.cancel", "cancel", payload);
        let context = Arc::new(launch.context.clone());
        // The held lookup does not hold up another command.
        let answer = commands::dispatch(launch.agents.clone(), context, frame);
        let reply = tokio::time::timeout(WAIT, answer).await?;
        gate.release.notify_one();
        Ok::<_, anyhow::Error>(reply)
    };
    let (spawned, cancelled) = tokio::join!(spawn(&launch), cancel);
    error(&cancelled?, "not_found");
    error(&spawned?, "cancelled");
    unlaunched(&launch).await;
    Ok(())
}

#[test]
fn a_lookup_uses_no_proxy() -> Result<()> {
    let proxy = std::net::TcpListener::bind("127.0.0.1:0")?;
    proxy.set_nonblocking(true)?;
    let address = format!("http://{}", proxy.local_addr()?);
    let mut child = std::process::Command::new(std::env::current_exe()?);
    child.args([
        "--exact",
        "node_agents::launch_tests::model_lookup_tests::lookup_with_a_proxy_child",
        "--ignored",
        "--nocapture",
    ]);
    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        child.env(name, &address);
    }
    let output = child
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "the lookup failed: {stdout}");
    assert!(stdout.contains("1 passed"), "the child ran no test");
    let asked = proxy.accept().map(|_| ()).map_err(|error| error.kind());
    assert_eq!(asked, Err(std::io::ErrorKind::WouldBlock));
    Ok(())
}

#[tokio::test]
// test-quality: allow UNCONDITIONAL_SKIP -- not a test: the child process that a_lookup_uses_no_proxy runs with --ignored under proxy variables
#[ignore = "subprocess helper that looks up a model under proxy variables"]
async fn lookup_with_a_proxy_child() -> Result<()> {
    let server = ModelServer::ollama(&["found"]).await?;
    let mut launch = claude_launch().await?;
    let base = format!("http://127.0.0.1:{}", server.port);
    look_up(&mut launch, "ollama", base, None);
    let reply = spawn(&launch).await?;
    assert_eq!(reply["result"]["model"], "found", "{reply}");
    assert_eq!(server.requests().len(), 1);
    Ok(())
}
