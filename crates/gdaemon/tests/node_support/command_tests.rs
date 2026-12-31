//! #24376: the dispatcher owns validation, run ordering and async preparation.
use super::*;
use gobby_daemon::{
    node_commands::{CONTRACT_VERSION, SandboxBackend},
    nodes::{
        agents::{commands::dispatch, workspace::retry_removals},
        channel::{ChannelTiming, serve_channel},
    },
};
use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

/// Real-time hang guard for the preparation barrier. The chain before the barrier runs git,
/// uv and sandbox compiles as child processes, so its wall time scales with host load:
/// about 6 s idle and 27 s with 36 extra CPU-bound processes on the test host. The guard
/// only has to outlast that; the 300 s preparation deadline itself runs on a virtual clock.
const WAIT: Duration = Duration::from_secs(120);

struct CommandsFixture {
    launch: LaunchFixture,
    ready: PathBuf,
    release: PathBuf,
}

impl CommandsFixture {
    async fn new(block_preparation: bool) -> Result<Self> {
        Self::build(block_preparation, false).await
    }

    /// Holds the sandbox policy compile, not the workspace seed, until the test releases it.
    async fn blocking_policy() -> Result<Self> {
        Self::build(false, true).await
    }

    async fn build(block_preparation: bool, block_policy: bool) -> Result<Self> {
        let mut launch = LaunchFixture::build(block_policy).await?;
        let source = source_repo(launch._root.path())?;
        // A real, tiny repository exercises workspace creation/removal. Only the
        // uv seed is scripted; it never invokes Python or the user's daemon.
        fs::write(
            source.join("pyproject.toml"),
            "[project]\nname='fixture'\nversion='0'\n",
        )?;
        fs::write(source.join("uv.lock"), "version = 1\n")?;
        git(&source, &["add", "pyproject.toml", "uv.lock"])?;
        git(&source, &["commit", "-q", "-m", "seed inputs"])?;
        launch.payload.source_root = source.display().to_string();
        launch.payload.project_id = PROJECT_ID.into();
        launch.payload.workspace = worktree_spawn("agent/commands");
        let ready = launch._root.path().join("seed-entered");
        let release = launch._root.path().join("seed-release");
        if !block_preparation {
            fs::write(&release, "release")?;
        }
        let cache = launch._root.path().join("seed-cache");
        fs::create_dir_all(&cache)?;
        fake_uv(
            &launch.tree.path("bin"),
            &cache,
            &format!(
                ": > '{}'\nwhile [ ! -f '{}' ]; do /bin/sleep 0.01; done\nexit 0\n",
                ready.display(),
                release.display()
            ),
        )?;
        {
            let mut state = launch.agents.state.lock().await;
            state.runs.clear();
            state.commit(&launch.agents.home, &launch.agents.changed)?;
        }
        Ok(Self {
            launch,
            ready,
            release,
        })
    }

    fn spawn(&self, request: &str) -> Value {
        command(request, "agent.spawn", json!(self.launch.payload))
    }

    fn cancel(&self, request: &str, run_id: &str, signal: &str) -> Value {
        command(
            request,
            "agent.cancel",
            json!({"run_id":run_id,"signal":signal}),
        )
    }

    async fn call(&self, frame: Value) -> Value {
        tokio::time::timeout(
            WAIT,
            dispatch(
                self.launch.agents.clone(),
                Arc::new(self.launch.context.clone()),
                frame,
            ),
        )
        .await
        .expect("dispatcher must answer without waiting for preparation")
    }

    async fn seed_entered(&self) {
        tokio::time::timeout(WAIT, async {
            while !self.ready.is_file() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("preparation must reach the isolated uv barrier");
    }

    fn release(&self) -> Result<()> {
        fs::write(&self.release, "release")?;
        Ok(())
    }

    /// Runs the dispatcher on a task so a test can observe it while it waits.
    fn spawn_dispatch(&self, frame: Value) -> AbortTask<Value> {
        AbortTask(tokio::spawn(dispatch(
            self.launch.agents.clone(),
            Arc::new(self.launch.context.clone()),
            frame,
        )))
    }

    async fn policy_entered(&self) {
        let (entered, _) = self
            .launch
            .policy
            .as_ref()
            .expect("blocking policy fixture");
        tokio::time::timeout(WAIT, async {
            while !entered.is_file() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("policy compile must reach its barrier");
    }

    fn release_policy(&self) -> Result<()> {
        let (_, release) = self
            .launch
            .policy
            .as_ref()
            .context("blocking policy fixture")?;
        fs::write(release, "release")?;
        Ok(())
    }

    async fn wait_state(&self, predicate: impl Fn(&AgentState) -> bool) {
        tokio::time::timeout(WAIT, async {
            loop {
                let changed = self.launch.agents.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if predicate(&*self.launch.agents.state.lock().await) {
                    break;
                }
                changed.await;
            }
        })
        .await
        .expect("dispatcher must settle durable state");
    }

    async fn wait_for_launch_or_exit(&self) {
        let id = &self.launch.payload.run_id;
        self.wait_state(|state| {
            state.exits.iter().any(|entry| &entry.exit.run_id == id)
                || state
                    .runs
                    .get(id)
                    .is_some_and(|run| run.phase == RunPhase::Launched)
        })
        .await;
    }

    async fn exit(&self, reason: ExitReason, launched: bool) -> Result<ReportExit> {
        let id = &self.launch.payload.run_id;
        self.wait_state(|state| state.exits.iter().any(|entry| &entry.exit.run_id == id))
            .await;
        let state = persisted_state(&self.launch.agents.home)?;
        let exit = state
            .exits
            .iter()
            .find(|entry| &entry.exit.run_id == id)
            .context("durable exit")?
            .exit
            .clone();
        assert_eq!(exit.reason, reason);
        assert_eq!(exit.launched, launched);
        // A launched exit keeps its record as Exited until a report carrying it gets 200.
        let retained = state.runs.get(id).map(|run| run.phase);
        assert_eq!(retained, launched.then_some(RunPhase::Exited));
        Ok(exit)
    }

    async fn known(&self, run_id: &str, terminal: &str) -> Result<()> {
        let mut state = self.launch.agents.state.lock().await;
        let mut record = run(RunPhase::Launched, None);
        record.terminal_id = terminal.into();
        record.host_terminal_id = Some(format!("host-{terminal}"));
        state.runs.insert(run_id.into(), record);
        state.commit(&self.launch.agents.home, &self.launch.agents.changed)?;
        Ok(())
    }
}

fn command(request: &str, name: &str, payload: Value) -> Value {
    json!({"type":"command","v":CONTRACT_VERSION,"request_id":request,
        "command":name,"payload":payload})
}

const ENDPOINT_ENV_KEY: &str = "GOBBY_CODEX_ENDPOINT_API_KEY";
const ENDPOINT_ENV_VALUE: &str = "fixture-only-endpoint-value";
const REFUSED_ENV_VALUE: &str = "fixture-only-refused-value";

// Inspect the admission result before releasing preparation, including on the RED revision.
async fn admit_env_spawn(
    fixture: &CommandsFixture,
    payload: &SpawnPayload,
) -> Result<commands::Dispatched> {
    let frame = command(&payload.run_id, "agent.spawn", json!(payload));
    let context = Arc::new(fixture.launch.context.clone());
    let admission = commands::admit(&fixture.launch.agents, &context, frame).await;
    let commands::Admitted::Answered(answer) = admission else {
        anyhow::bail!("spawn must return an admission answer");
    };
    Ok(answer)
}

async fn assert_env_refusal<'a>(
    fixture: &CommandsFixture,
    run_id: &str,
    answer: &'a commands::Dispatched,
) -> Result<&'a str> {
    let reply = &answer.reply;
    assert_eq!(reply["request_id"], run_id);
    assert_eq!(reply["ok"], false, "extra_env refusal for {run_id}");
    assert_eq!(reply["error"]["code"], "invalid_payload");
    assert_eq!(reply["error"]["stage"], "none");
    let message = reply["error"]["message"]
        .as_str()
        .context("refusal detail")?;
    assert!(!message.contains(ENDPOINT_ENV_VALUE));
    assert!(!message.contains(REFUSED_ENV_VALUE));
    {
        let state = fixture.launch.agents.state.lock().await;
        assert!(!state.runs.contains_key(run_id));
        assert!(!state.cancelled.contains_key(run_id));
    }
    let home = &fixture.launch.agents.home;
    let persisted = persisted_state(home)?;
    assert!(!persisted.runs.contains_key(run_id));
    assert!(!persisted.cancelled.contains_key(run_id));
    assert!(
        !fixture.ready.try_exists()?,
        "workspace preparation started"
    );
    assert!(!home.join("prompt-modes").try_exists()?, "preflight ran");
    assert!(
        !home
            .join("node/prompts")
            .join(format!("{run_id}.md"))
            .try_exists()?
    );
    assert!(launch_methods(fixture).is_empty(), "host launch requested");
    Ok(message)
}

#[tokio::test]
async fn node_spawn_refuses_unapproved_extra_env_before_effects() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let refused = REFUSED_ENV_VALUE;
    let endpoint = ENDPOINT_ENV_KEY;
    let nul_value = format!("{refused}\0");
    for (label, provider, resume, key, value) in [
        ("other-provider", "claude", false, endpoint, refused),
        (
            "endpoint-case",
            "codex",
            false,
            "gobby_codex_endpoint_api_key",
            refused,
        ),
        ("path-case", "codex", false, "Path", refused),
        ("identity", "codex", true, "GOBBY_SESSION_ID", refused),
        ("unknown", "codex", false, "UNRECOGNIZED_FIXTURE", refused),
        ("node-options", "codex", false, "NODE_OPTIONS", refused),
        ("node-path", "codex", false, "NODE_PATH", refused),
        ("ld-preload", "codex", false, "LD_PRELOAD", refused),
        (
            "ld-library-path",
            "codex",
            false,
            "LD_LIBRARY_PATH",
            refused,
        ),
        ("ld-audit", "codex", false, "LD_AUDIT", refused),
        ("dyld", "codex", false, "DYLD_INSERT_LIBRARIES", refused),
        ("bash-env", "codex", false, "BASH_ENV", refused),
        ("zdotdir", "codex", false, "ZDOTDIR", refused),
        ("empty-key", "codex", false, "", refused),
        ("equals-key", "codex", false, "INVALID=NAME", refused),
        ("nul-key", "codex", false, "INVALID\0NAME", refused),
        ("nul-value", "codex", false, endpoint, &nul_value),
    ] {
        let mut payload = fixture.launch.payload.clone();
        payload.run_id = label.into();
        payload.provider = provider.into();
        if resume {
            payload.resume_session_id = Some("fixture-resume".into());
            payload.prompt_transport = Some(PromptTransport::PrivateV1);
            payload.prompt.clear();
        }
        payload.extra_env.insert(key.into(), value.into());
        let answer = admit_env_spawn(&fixture, &payload).await?;
        let message = assert_env_refusal(&fixture, label, &answer).await?;
        let name = format!("\"{}\"", key.escape_default());
        assert!(message.contains(&name), "missing refused name for {label}");
    }
    Ok(())
}

#[tokio::test]
async fn node_spawn_reports_bounded_sorted_extra_env_name_only() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let mut payload = fixture.launch.payload.clone();
    payload.provider = "codex".into();
    payload
        .extra_env
        .insert("Z_UNKNOWN".into(), REFUSED_ENV_VALUE.into());
    payload
        .extra_env
        .insert(ENDPOINT_ENV_KEY.into(), ENDPOINT_ENV_VALUE.into());
    payload
        .extra_env
        .insert(format!("A\n{}", "x".repeat(250)), REFUSED_ENV_VALUE.into());
    let answer = admit_env_spawn(&fixture, &payload).await?;
    let message = assert_env_refusal(&fixture, &payload.run_id, &answer).await?;
    assert!(
        message.contains("\"A\\n"),
        "first sorted key must be escaped"
    );
    assert!(!message.chars().any(char::is_control));
    assert!(!message.contains("Z_UNKNOWN"));
    assert!(!message.contains(ENDPOINT_ENV_KEY));
    assert!(
        message.len() <= 128,
        "refused key diagnostic must be bounded"
    );
    Ok(())
}

#[tokio::test]
async fn node_spawn_accepts_empty_extra_env_for_every_provider() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    for provider in ["claude", "codex", "grok", "droid", "agy"] {
        let mut payload = fixture.launch.payload.clone();
        payload.run_id = format!("empty-env-{provider}");
        payload.provider = provider.into();
        let answer = admit_env_spawn(&fixture, &payload).await?;
        ok(&answer.reply, &payload.run_id, json!({"accepted": true}));
    }
    assert!(launch_methods(&fixture).is_empty());
    Ok(())
}

#[tokio::test]
async fn node_spawn_refuses_path_and_accepts_a_corrected_retry() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let mut payload = fixture.launch.payload.clone();
    payload
        .extra_env
        .insert("PATH".into(), REFUSED_ENV_VALUE.into());
    let answer = admit_env_spawn(&fixture, &payload).await?;
    let message = assert_env_refusal(&fixture, &payload.run_id, &answer).await?;
    assert!(message.contains("\"PATH\""));
    payload.extra_env.clear();
    let retry = admit_env_spawn(&fixture, &payload).await?;
    ok(&retry.reply, &payload.run_id, json!({"accepted": true}));
    Ok(())
}

#[tokio::test]
async fn node_spawn_preserves_codex_endpoint_env_and_accepted_duplicate_reply() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let mut payload = fixture.launch.payload.clone();
    payload.provider = "codex".into();
    payload.provider_args.clear();
    payload
        .extra_env
        .insert(ENDPOINT_ENV_KEY.into(), ENDPOINT_ENV_VALUE.into());
    let codex = fixture.launch.tree.path("bin").join("codex");
    executable(
        &codex,
        &format!("test \"${{{ENDPOINT_ENV_KEY}:-}}\" = '{ENDPOINT_ENV_VALUE}'"),
    )?;
    let first = admit_env_spawn(&fixture, &payload).await?;
    ok(&first.reply, &payload.run_id, json!({"accepted": true}));

    payload
        .extra_env
        .insert("PATH".into(), REFUSED_ENV_VALUE.into());
    let duplicate = admit_env_spawn(&fixture, &payload).await?;
    ok(&duplicate.reply, &payload.run_id, json!({"accepted": true}));
    drop(duplicate);
    assert!(launch_methods(&fixture).is_empty());
    first.delivered();

    let host = &fixture.launch.host;
    tokio::time::timeout(WAIT, host.wait_for_requests("spawn_commit", 1)).await?;
    let requests = host.requests();
    let mut spawns = requests
        .iter()
        .filter(|request| request["method"] == "spawn");
    let spawn = spawns.next().context("prepared host spawn")?;
    assert!(spawns.next().is_none(), "duplicate must not launch again");
    let env: BTreeMap<String, String> = serde_json::from_value(spawn["env"].clone())?;
    let child = tokio::process::Command::new(codex)
        .env_clear()
        .envs(env)
        .status()
        .await?;
    assert!(
        child.success(),
        "isolated provider child must receive endpoint env"
    );
    Ok(())
}

fn ok(reply: &Value, request: &str, result: Value) {
    assert_eq!(reply["type"], "reply");
    assert_eq!(reply["request_id"], request);
    assert_eq!(reply["v"], CONTRACT_VERSION);
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"], result);
}

fn error(reply: &Value, request: &str, code: &str, stage: &str) {
    assert_eq!(reply["type"], "reply");
    assert_eq!(reply["request_id"], request);
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], code);
    assert_eq!(reply["error"]["stage"], stage);
}

fn write(request: &str, terminal: &str, data: &str) -> Value {
    command(
        request,
        "terminal.write",
        json!({"terminal_id":terminal,"kind":"text","data":data,"submit":true}),
    )
}

/// The host takes write data as base64 under `encoding` `utf8-b64`; decodes it to the text.
fn written_text(request: &Value) -> String {
    assert_eq!(request["encoding"], "utf8-b64");
    let data = request["data"].as_str().unwrap_or_default();
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
        .expect("write data is base64");
    String::from_utf8(bytes).expect("write data is utf-8")
}

/// Serves the node channel over an in-memory socket of `capacity` bytes; returns the peer end.
async fn serve_duplex(
    fixture: &CommandsFixture,
    capacity: usize,
) -> WebSocketStream<tokio::io::DuplexStream> {
    serve_duplex_for(fixture, capacity, WAIT).await
}

async fn serve_duplex_for(
    fixture: &CommandsFixture,
    capacity: usize,
    idle_timeout: Duration,
) -> WebSocketStream<tokio::io::DuplexStream> {
    let (peer, server) = tokio::io::duplex(capacity);
    let timing = ChannelTiming {
        idle_timeout,
        ping_interval: Duration::from_secs(3600),
        ..ChannelTiming::default()
    };
    let socket = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    tokio::spawn(serve_channel(
        socket,
        Arc::clone(&fixture.launch.agents),
        Arc::new(fixture.launch.context.clone()),
        timing,
    ));
    WebSocketStream::from_raw_socket(peer, Role::Client, None).await
}

async fn next_reply<S>(socket: &mut WebSocketStream<S>) -> Result<Value>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures_util::StreamExt;
    let frame = tokio::time::timeout(WAIT, socket.next())
        .await?
        .context("channel closed")??;
    Ok(serde_json::from_str(frame.to_text()?)?)
}

/// The write and kill methods the host received, in arrival order.
fn host_methods(fixture: &CommandsFixture) -> Vec<String> {
    fixture
        .launch
        .host
        .requests()
        .iter()
        .filter(|r| r["method"] == "write" || r["method"] == "kill")
        .map(|r| r["method"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The launch lifecycle requests the fake host received, in order.
fn launch_methods(fixture: &CommandsFixture) -> Vec<String> {
    fixture
        .launch
        .host
        .requests()
        .iter()
        .filter_map(|r| r["method"].as_str())
        .filter(|method| matches!(*method, "spawn" | "spawn_commit" | "kill"))
        .map(str::to_owned)
        .collect()
}

fn workspace_path(fixture: &CommandsFixture, run_id: &str) -> Result<PathBuf> {
    let state = persisted_state(&fixture.launch.agents.home)?;
    Ok(state.runs[run_id]
        .workspace
        .as_ref()
        .context("prepared workspace")?
        .path
        .clone())
}

#[tokio::test]
async fn node_channel_dispatches_command_frames() -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use gobby_daemon::nodes::channel::{ChannelTiming, run_client};
    use tokio_tungstenite::tungstenite::Message;

    let home = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let path = home.path().join("bootstrap.yaml");
    fs::write(
        &path,
        format!(
            "datastore_mode: remote\nhub_daemon_url: http://{}\napi_key: command-fixture-key\nbind_host: 127.0.0.1\n",
            listener.local_addr()?
        ),
    )?;
    let bootstrap =
        parse_hub_database_bootstrap(&fs::read_to_string(&path)?)?.context("bootstrap")?;
    let (node, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())?.context("node")?;
    let client = AbortTask(tokio::spawn(run_client(node, ChannelTiming::default())));
    let (stream, _) = tokio::time::timeout(WAIT, listener.accept()).await??;
    let mut socket = tokio_tungstenite::accept_async(stream).await?;
    let hello = tokio::time::timeout(WAIT, socket.next())
        .await?
        .context("hello")??;
    assert_eq!(
        serde_json::from_str::<Value>(hello.to_text()?)?["type"],
        "hello"
    );
    socket
        .send(Message::Text(
            json!({"type":"ack","machine_id":"00000000-0000-0000-0000-000000000001"})
                .to_string()
                .into(),
        ))
        .await?;
    // Non-command traffic must leave the writer available for the next reply.
    socket.send(Message::Ping(vec![1, 2, 3].into())).await?;
    let mut frame = command("wire-request", "agent.spawn", json!({}));
    frame["v"] = json!(CONTRACT_VERSION + 1);
    socket.send(Message::Text(frame.to_string().into())).await?;
    let reply = tokio::time::timeout(WAIT, async {
        while let Some(frame) = socket.next().await {
            if let Message::Text(text) = frame? {
                return serde_json::from_str::<Value>(&text).map_err(anyhow::Error::from);
            }
        }
        anyhow::bail!("channel closed before command reply")
    })
    .await;
    assert!(
        reply.is_ok(),
        "run_client ignored a command frame instead of replying"
    );
    error(&reply??, "wire-request", "unsupported_version", "none");
    assert!(persisted_state(home.path())?.runs.is_empty());
    drop(client);
    Ok(())
}

#[tokio::test]
async fn dispatch_rejects_bad_frames() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let before = persisted_state(&fixture.launch.agents.home)?;
    let mut cases = Vec::new();
    let mut version = fixture.spawn("version");
    version["v"] = json!(CONTRACT_VERSION + 1);
    cases.push((version, "unsupported_version"));
    cases.push((
        command("unknown", "agent.dance", json!({})),
        "unknown_command",
    ));
    cases.push((
        command("malformed", "agent.spawn", json!({"run_id":7})),
        "invalid_payload",
    ));
    for (request, field, value) in [
        ("provider", "provider", json!("unregistered-provider")),
        (
            "missing-root",
            "source_root",
            json!(fixture.launch._root.path().join("missing")),
        ),
        (
            "file-root",
            "source_root",
            json!(fixture.launch._root.path().join("seed-release")),
        ),
    ] {
        let mut frame = fixture.spawn(request);
        frame["payload"][field] = value;
        cases.push((frame, "invalid_payload"));
    }
    for (frame, code) in cases {
        let request = frame["request_id"]
            .as_str()
            .context("request id")?
            .to_owned();
        error(&fixture.call(frame).await, &request, code, "none");
        assert_eq!(persisted_state(&fixture.launch.agents.home)?, before);
        assert!(!fixture.ready.exists());
        assert!(fixture.launch.host.requests().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn unattended_workspace_remove_is_not_admitted_on_the_node() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let before = persisted_state(&fixture.launch.agents.home)?;
    let frame = command(
        "unattended-remove",
        "workspace.remove",
        json!({
            "project_id": PROJECT_ID,
            "mode": "worktree",
            "path": fixture.launch._root.path().join("unattended-checkout"),
            "source_root": fixture.launch.payload.source_root,
            "branch_name": "unattended-checkout",
            "force": false,
            "force_delete_branch": false,
            "merged_into": null,
        }),
    );
    error(
        &fixture.call(frame).await,
        "unattended-remove",
        "unknown_command",
        "none",
    );
    assert_eq!(persisted_state(&fixture.launch.agents.home)?, before);
    Ok(())
}

#[tokio::test]
async fn node_cancel_and_removal_retry_preserve_a_recreated_workspace() -> Result<()> {
    let fixture = CommandsFixture::new(true).await?;
    let run = &fixture.launch.payload.run_id;
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted":true}),
    );
    fixture.seed_entered().await;
    let state = persisted_state(&fixture.launch.agents.home)?;
    let record = state.runs[run]
        .workspace
        .as_ref()
        .context("recorded workspace")?;
    let workspace = record.path.to_str().context("workspace path")?;
    let moved = fixture.launch._root.path().join("first-workspace");
    let moved_path = moved.to_str().context("moved workspace path")?;
    git(
        &record.source_root,
        &["worktree", "move", workspace, moved_path],
    )?;
    git(&moved, &["switch", "--detach"])?;
    git(
        &record.source_root,
        &["worktree", "add", workspace, &record.branch_name],
    )?;

    ok(
        &fixture.call(fixture.cancel("cancel", run, "TERM")).await,
        "cancel",
        json!({"stopped":true}),
    );
    fixture.exit(ExitReason::Cancelled, false).await?;
    assert!(
        record.path.is_dir(),
        "cancellation removed a different workspace"
    );
    assert!(
        persisted_state(&fixture.launch.agents.home)?
            .removals
            .contains_key(run)
    );
    retry_removals(&fixture.launch.agents).await?;
    assert!(record.path.is_dir(), "retry removed a different workspace");
    assert!(
        persisted_state(&fixture.launch.agents.home)?
            .removals
            .contains_key(run)
    );
    Ok(())
}

#[tokio::test]
async fn spawn_accepts_before_preparing() -> Result<()> {
    let fixture = CommandsFixture::new(true).await?;
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted":true}),
    );
    assert!(
        persisted_state(&fixture.launch.agents.home)?
            .runs
            .contains_key(&fixture.launch.payload.run_id),
        "acceptance must be durable before reply"
    );
    fixture.seed_entered().await;
    assert!(
        !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn")
    );
    let before = persisted_state(&fixture.launch.agents.home)?;
    ok(
        &fixture.call(fixture.spawn("duplicate")).await,
        "duplicate",
        json!({"accepted":true}),
    );
    assert_eq!(persisted_state(&fixture.launch.agents.home)?, before);
    fixture.release()?;
    let id = &fixture.launch.payload.run_id;
    fixture
        .wait_state(|state| {
            state
                .runs
                .get(id)
                .is_some_and(|r| r.phase == RunPhase::Launched)
        })
        .await;
    let requests = fixture.launch.host.requests();
    assert_eq!(
        requests.iter().filter(|r| r["method"] == "spawn").count(),
        1
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["method"] == "spawn_commit")
            .count(),
        1
    );
    let before = persisted_state(&fixture.launch.agents.home)?;
    ok(
        &fixture.call(fixture.spawn("live-duplicate")).await,
        "live-duplicate",
        json!({"accepted":true}),
    );
    assert_eq!(persisted_state(&fixture.launch.agents.home)?, before);
    Ok(())
}

#[tokio::test]
async fn node_refuses_claude_launch_and_retires_unready_isolation() -> Result<()> {
    let fixture = CommandsFixture::new(true).await?;
    let claude_config = fixture.launch.context.home.join(".claude.json");
    if claude_config.is_file() {
        fs::remove_file(&claude_config)?;
    }
    fs::create_dir(&claude_config)?;
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted":true}),
    );
    fixture.seed_entered().await;
    let id = &fixture.launch.payload.run_id;
    let workspace = workspace_path(&fixture, id)?;
    fixture.release()?;
    fixture.wait_for_launch_or_exit().await;

    assert_eq!(count(&fixture.launch.host, "spawn"), 0);
    fixture.exit(ExitReason::PrepareFailed, false).await?;
    assert!(!workspace.try_exists()?, "unusable worktree was retained");
    Ok(())
}

#[tokio::test]
async fn node_probes_the_prepared_workspace_with_the_run_identity_before_launch() -> Result<()> {
    let mut fixture = CommandsFixture::new(false).await?;
    let (gcode, envelope) = fixture.launch.code_index_probe_paths()?;
    let root = fixture.launch._root.path();
    let phases = root.join("preflight-phases");
    let waiting = root.join("preflight-waiting");
    let release = root.join("preflight-release");
    let machine = CODE_INDEX_FIXTURE_MACHINE;
    let payload = &fixture.launch.payload;
    executable(
        &gcode,
        &format!(
            "test -f .gobby/isolation.json || exit 1
             test \"$GOBBY_AGENT_RUN_ID\" = '{}' || exit 2
             test \"$GOBBY_PROJECT_ID\" = '{}' || exit 3
             test \"$GOBBY_SESSION_ID\" = '{}' || exit 4
             test \"$GOBBY_MACHINE_ID\" = '{machine}' || exit 5
             test \"$GOBBY_MANAGED_EXECUTION_BOOTSTRAP\" = '{}' || exit 6
             case \"$1\" in
               status) label=connected ;;
               pin) label=pinned ;;
               index) label=indexed ;;
               search-content) label=searched ;;
               *) exit 7 ;;
             esac
             printf '%s\\n' \"$label\" >> '{}'
             if [ \"$label\" = searched ]; then
               : > '{}'
               while [ ! -f '{}' ]; do /bin/sleep 0.01; done
             fi",
            payload.run_id,
            payload.project_id,
            payload.session_id,
            envelope.display(),
            phases.display(),
            waiting.display(),
            release.display(),
        ),
    )?;

    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted":true}),
    );
    let entered = tokio::select! {
        () = fixture.wait_for_launch_or_exit() => false,
        result = tokio::time::timeout(WAIT, async {
            while !waiting.try_exists()? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, std::io::Error>(())
        }) => result.is_ok_and(|waiting| waiting.is_ok()),
    };
    let launches_before_probe_finished = count(&fixture.launch.host, "spawn");
    fs::write(release, "release")?;
    assert!(entered, "node settled without its scoped code-index probe");
    assert_eq!(launches_before_probe_finished, 0);
    fixture.wait_for_launch_or_exit().await;
    assert_eq!(
        fs::read_to_string(phases)?,
        "connected\npinned\nindexed\nsearched\n"
    );
    assert_eq!(count(&fixture.launch.host, "spawn"), 1);
    Ok(())
}

#[tokio::test]
async fn node_launch_uses_the_hub_prompt_after_code_index_preflight_fails() -> Result<()> {
    use crate::node_support::{fake_hub, node_home};
    use gobby_daemon::{
        front_door::relay::HubRelay, nodes::hooks::ledger::Ledger, state::NodeServices,
    };

    let mut fixture = CommandsFixture::new(false).await?;
    let (gcode, _) = fixture.launch.code_index_probe_paths()?;
    let hub = fake_hub::FakeHub::start().await?;
    let node_home = node_home::NodeHome::new(&hub)?;
    let route = "/api/nodes/runs/code-index-warning";
    let notice = "Synthetic hub index warning";
    let prompt = fixture.launch.payload.prompt.clone();
    hub.script(
        route,
        vec![(
            axum::http::StatusCode::OK,
            json!({"prompt": format!("{prompt}\n{notice}")}),
        )],
    );
    let home = &fixture.launch.agents.home;
    let raw_probe_output = "private fixture probe output";
    let probed = home.join("preflight-probe-ran");
    executable(
        &gcode,
        &format!(
            ": > '{}'\nprintf '%s\\n' '{raw_probe_output}' >&2\nexit 1",
            probed.display()
        ),
    )?;
    let id = &fixture.launch.payload.run_id;
    let prompt_path = home.join("node/prompts").join(format!("{id}.md"));
    let prompt_seen = home.join("hub-warning-seen");
    let node = monitor_node(
        &fixture.launch.tree,
        &format!(
            "/usr/bin/grep -Fq '{notice}' '{}' && : > '{}'\nexit 0\n",
            prompt_path.display(),
            prompt_seen.display(),
        ),
    )?;
    fixture.launch.context.installation = srt_installation(&fixture.launch.tree, node);
    let services = Arc::new(NodeServices {
        bootstrap_path: node_home.node.bootstrap_path.clone(),
        relay: HubRelay::new(&hub.origin, None)?,
        serves_attachments: false,
        serves_chat_history: false,
        hook_ledger: Ledger::new(home.join("hooks/inbox")),
        agents: Arc::clone(&fixture.launch.agents),
        launch: Arc::new(fixture.launch.context.clone()),
    });
    services
        .agents
        .services
        .set(Arc::downgrade(&services))
        .ok()
        .context("fixture services")?;

    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted":true}),
    );
    fixture.wait_for_launch_or_exit().await;

    let requests = hub.requests();
    let warnings: Vec<_> = requests
        .iter()
        .filter(|request| request.path == route)
        .collect();
    assert!(probed.try_exists()?, "node never ran the failed probe");
    assert_eq!(warnings.len(), 1);
    let warning = warnings[0];
    assert!(warning.headers.contains_key("authorization"));
    assert_eq!(warning.body["run_id"], *id);
    assert_eq!(warning.body["warning"]["preflight"], "best_effort");
    assert_eq!(warning.body["prompt"], prompt);
    assert!(
        !warning.body["warning"]["message"]
            .as_str()
            .context("warning")?
            .contains(raw_probe_output)
    );
    assert!(prompt_seen.try_exists()?, "launch ignored the hub's prompt");
    assert_eq!(count(&fixture.launch.host, "spawn"), 1);
    hub.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn spawn_refused_at_capacity() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    {
        let mut state = fixture.launch.agents.state.lock().await;
        for index in 0..1000 {
            let phase = if index % 2 == 0 {
                RunPhase::Accepted
            } else {
                RunPhase::Launched
            };
            state
                .runs
                .insert(format!("occupied-{index}"), run(phase, None));
        }
        state.commit(&fixture.launch.agents.home, &fixture.launch.agents.changed)?;
    }
    let before = persisted_state(&fixture.launch.agents.home)?;
    error(
        &fixture.call(fixture.spawn("capacity")).await,
        "capacity",
        "command_failed",
        "none",
    );
    assert_eq!(persisted_state(&fixture.launch.agents.home)?, before);
    assert!(!fixture.ready.exists());
    assert!(fixture.launch.host.requests().is_empty());
    Ok(())
}

#[tokio::test]
async fn spawn_accepted_beside_exited_records() -> Result<()> {
    let fixture = CommandsFixture::new(true).await?;
    {
        let mut state = fixture.launch.agents.state.lock().await;
        for index in 0..1000 {
            state
                .runs
                .insert(format!("exited-{index}"), run(RunPhase::Exited, None));
        }
        state.commit(&fixture.launch.agents.home, &fixture.launch.agents.changed)?;
    }
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted":true}),
    );
    assert!(
        persisted_state(&fixture.launch.agents.home)?
            .runs
            .contains_key(&fixture.launch.payload.run_id),
        "exited records must not refuse a new run"
    );
    Ok(())
}

#[tokio::test]
async fn spawn_counts_only_live_runs_beside_exited() -> Result<()> {
    let fixture = CommandsFixture::new(true).await?;
    {
        let mut state = fixture.launch.agents.state.lock().await;
        for index in 0..1000 {
            state
                .runs
                .insert(format!("exited-{index}"), run(RunPhase::Exited, None));
        }
        for index in 0..999 {
            state
                .runs
                .insert(format!("live-{index}"), run(RunPhase::Launched, None));
        }
        state.commit(&fixture.launch.agents.home, &fixture.launch.agents.changed)?;
    }
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted":true}),
    );
    Ok(())
}

#[tokio::test]
async fn cancel_before_launch() -> Result<()> {
    let fixture = CommandsFixture::new(true).await?;
    let id = &fixture.launch.payload.run_id;
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted":true}),
    );
    fixture.seed_entered().await;
    let state = persisted_state(&fixture.launch.agents.home)?;
    let workspace = state.runs[id]
        .workspace
        .as_ref()
        .context("prepared workspace")?
        .path
        .clone();
    assert!(workspace.is_dir());
    ok(
        &fixture.call(fixture.cancel("cancel", id, "TERM")).await,
        "cancel",
        json!({"stopped":true}),
    );
    assert!(
        persisted_state(&fixture.launch.agents.home)?
            .cancelled
            .contains_key(id),
        "cancel record must be durable before reply"
    );
    fixture.exit(ExitReason::Cancelled, false).await?;
    assert!(!workspace.exists());
    assert!(
        !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn")
    );
    let before = persisted_state(&fixture.launch.agents.home)?;
    error(
        &fixture.call(fixture.spawn("late")).await,
        "late",
        "cancelled",
        "none",
    );
    assert_eq!(persisted_state(&fixture.launch.agents.home)?, before);
    error(
        &fixture
            .call(fixture.cancel("unknown", "never-accepted", "TERM"))
            .await,
        "unknown",
        "not_found",
        "none",
    );
    assert!(
        persisted_state(&fixture.launch.agents.home)?
            .cancelled
            .contains_key("never-accepted"),
        "unknown cancels still fence later spawns"
    );
    let mut late = fixture.spawn("unknown-late");
    late["payload"]["run_id"] = json!("never-accepted");
    error(
        &fixture.call(late).await,
        "unknown-late",
        "cancelled",
        "none",
    );
    Ok(())
}

#[tokio::test]
async fn cancel_launched_run() -> Result<()> {
    for signal in ["TERM", "KILL"] {
        let fixture = CommandsFixture::new(false).await?;
        let id = &fixture.launch.payload.run_id;
        fixture.known(id, "fixture-terminal").await?;
        // The existing watcher fixture emits this host identity.
        {
            let mut state = fixture.launch.agents.state.lock().await;
            state
                .runs
                .get_mut(id)
                .context("known run")?
                .host_terminal_id = Some("fixture-host-terminal".into());
            state.commit(&fixture.launch.agents.home, &fixture.launch.agents.changed)?;
        }
        let watcher = tokio::spawn({
            let agents = fixture.launch.agents.clone();
            async move { watch_exits(&agents).await }
        });
        let watcher = AbortTask(watcher);
        tokio::time::timeout(WAIT, async {
            while !fixture
                .launch
                .host
                .requests()
                .iter()
                .any(|r| r["method"] == "subscribe_events")
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        ok(
            &fixture.call(fixture.cancel("kill", id, signal)).await,
            "kill",
            json!({"stopped":true}),
        );
        let state = persisted_state(&fixture.launch.agents.home)?;
        assert!(state.cancelled.contains_key(id));
        assert!(state.runs.contains_key(id), "watcher owns exit settlement");
        let requests = fixture.launch.host.requests();
        let kill = requests
            .iter()
            .find(|r| r["method"] == "kill")
            .context("host kill")?;
        assert_eq!(kill["host_terminal_id"], "fixture-host-terminal");
        assert_eq!(kill["signal"], signal);
        error(
            &fixture.call(fixture.spawn("cancelled-live")).await,
            "cancelled-live",
            "cancelled",
            "none",
        );
        fixture.launch.host.terminal_exited()?;
        fixture.exit(ExitReason::Cancelled, true).await?;
        drop(watcher);
    }
    Ok(())
}

#[tokio::test]
async fn cancel_with_stale_terminal_keeps_the_current_run() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let run_id = &fixture.launch.payload.run_id;
    let current_terminal = uuid::Uuid::new_v4().to_string();
    let stale_terminal = uuid::Uuid::new_v4().to_string();
    fixture.known(run_id, &current_terminal).await?;

    let reply = fixture
        .call(command(
            "cancel-stale",
            "agent.cancel",
            json!({"run_id": run_id, "terminal_id": stale_terminal, "signal": "KILL"}),
        ))
        .await;

    error(&reply, "cancel-stale", "terminal_mismatch", "none");
    let state = persisted_state(&fixture.launch.agents.home)?;
    assert!(!state.cancelled.contains_key(run_id));
    assert_eq!(
        state.runs.get(run_id).context("current run")?.terminal_id,
        current_terminal,
    );
    assert!(host_methods(&fixture).is_empty());
    Ok(())
}

#[tokio::test]
async fn stop_exact_requires_original_epoch_to_prove_absence() -> Result<()> {
    for (expected_epoch, status) in [
        (Some(fake_gterm::EPOCH), "absent"),
        (Some("different-host-epoch"), "unproven"),
        (None, "unproven"),
    ] {
        let fixture = CommandsFixture::new(false).await?;
        let run_id = &fixture.launch.payload.run_id;
        let terminal_id = uuid::Uuid::new_v4().to_string();
        fixture.known(run_id, &terminal_id).await?;

        let reply = fixture
            .call(command(
                "stop-exact",
                "agent.stop_exact",
                json!({
                    "run_id": run_id,
                    "terminal_id": terminal_id,
                    "expected_host_epoch": expected_epoch,
                    "signal": "KILL",
                }),
            ))
            .await;

        ok(
            &reply,
            "stop-exact",
            json!({"status": status, "observed_host_epoch": fake_gterm::EPOCH}),
        );
        assert!(host_methods(&fixture).is_empty());
        assert!(
            fixture
                .launch
                .host
                .requests()
                .iter()
                .any(|request| request["method"] == "list"),
            "absence is checked against authenticated host inventory",
        );
        if expected_epoch.is_none() {
            let before = persisted_state(&fixture.launch.agents.home)?;
            assert!(before.cancelled.contains_key(run_id));
            let mut late = fixture.spawn("late-null-epoch");
            late["payload"]["terminal_id"] = json!(terminal_id);
            error(
                &fixture.call(late).await,
                "late-null-epoch",
                "cancelled",
                "none",
            );
            assert_eq!(persisted_state(&fixture.launch.agents.home)?, before);
            assert!(host_methods(&fixture).is_empty());
        }
    }
    Ok(())
}

#[tokio::test]
async fn stop_exact_kills_only_the_present_pair_at_the_original_epoch() -> Result<()> {
    let (reply, kills) = stop_exact_present(
        Some(fake_gterm::EPOCH),
        "KILL",
        fake_gterm::KillOutcome::Stopped,
    )
    .await?;
    ok(
        &reply,
        "stop-present",
        json!({"status":"stopped","observed_host_epoch":fake_gterm::EPOCH}),
    );
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0]["host_terminal_id"], "exact-host-slot");
    assert_eq!(kills[0]["signal"], "KILL");
    Ok(())
}

#[tokio::test]
async fn stop_exact_leaves_a_present_pair_at_an_unproven_changed_epoch() -> Result<()> {
    let (reply, kills) = stop_exact_present(
        Some("previous-host-epoch"),
        "KILL",
        fake_gterm::KillOutcome::Stopped,
    )
    .await?;
    ok(
        &reply,
        "stop-present",
        json!({"status":"unproven","observed_host_epoch":fake_gterm::EPOCH}),
    );
    assert!(kills.is_empty());
    Ok(())
}

#[tokio::test]
async fn stop_exact_leaves_a_present_pair_without_an_epoch_witness() -> Result<()> {
    let (reply, kills) = stop_exact_present(None, "KILL", fake_gterm::KillOutcome::Stopped).await?;
    ok(
        &reply,
        "stop-present",
        json!({"status":"unproven","observed_host_epoch":fake_gterm::EPOCH}),
    );
    assert!(kills.is_empty());
    Ok(())
}

#[tokio::test]
async fn stop_exact_is_unproven_after_term_if_pair_is_still_listed() -> Result<()> {
    let (reply, kills) = stop_exact_present(
        Some(fake_gterm::EPOCH),
        "TERM",
        fake_gterm::KillOutcome::StillListed,
    )
    .await?;
    ok(
        &reply,
        "stop-present",
        json!({"status":"unproven","observed_host_epoch":fake_gterm::EPOCH}),
    );
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0]["signal"], "TERM");
    Ok(())
}

#[tokio::test]
async fn stop_exact_is_unproven_if_killed_false_and_pair_is_absent() -> Result<()> {
    let (reply, kills) = stop_exact_present(
        Some(fake_gterm::EPOCH),
        "TERM",
        fake_gterm::KillOutcome::AbsentWithoutProof,
    )
    .await?;
    ok(
        &reply,
        "stop-present",
        json!({"status":"unproven","observed_host_epoch":fake_gterm::EPOCH}),
    );
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0]["signal"], "TERM");
    Ok(())
}

#[tokio::test]
async fn stop_exact_reconnects_and_stops_the_carried_pair_after_handover() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let run_id = uuid::Uuid::new_v4().to_string();
    let terminal_id = uuid::Uuid::new_v4().to_string();
    fixture.known(&run_id, &terminal_id).await?;
    let host = &fixture.launch.host;
    host.set_inventory(vec![json!({
        "terminal_id": terminal_id, "spawn_key": run_id,
        "host_terminal_id": "carried-slot", "pgid": 42, "start_time": 1.0,
    })]);
    let control = &fixture.launch.agents.host;
    let before = control.call(|client| Box::pin(client.ping())).await?;
    assert_eq!(before.generation, Some(0));
    let request_offset = host.requests().len();
    host.advance_generation();
    host.drop_next_list();

    let reply = fixture
        .call(command(
            "stop-carried-slot",
            "agent.stop_exact",
            json!({
                "run_id": run_id, "terminal_id": terminal_id,
                "expected_host_epoch": before.host_epoch, "signal": "TERM",
            }),
        ))
        .await;

    ok(
        &reply,
        "stop-carried-slot",
        json!({"status":"stopped","observed_host_epoch":fake_gterm::EPOCH}),
    );
    let requests = host.requests();
    let methods: Vec<_> = requests[request_offset..]
        .iter()
        .filter_map(|request| request["method"].as_str())
        .filter(|method| matches!(*method, "list" | "hello" | "kill"))
        .collect();
    assert_eq!(methods, ["list", "hello", "list", "kill", "list"]);
    let kill = requests[request_offset..]
        .iter()
        .find(|request| request["method"] == "kill")
        .context("carried slot gets a kill request")?;
    assert_eq!(kill["host_terminal_id"], "carried-slot");
    let after = control.call(|client| Box::pin(client.ping())).await?;
    assert_eq!(after.host_epoch, before.host_epoch);
    assert_eq!(after.generation, Some(1));
    Ok(())
}

#[tokio::test]
async fn stop_exact_of_an_old_slot_keeps_the_replacement_run_alive() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let run_id = uuid::Uuid::new_v4().to_string();
    let old_terminal = uuid::Uuid::new_v4().to_string();
    let replacement = uuid::Uuid::new_v4().to_string();
    fixture.known(&run_id, &replacement).await?;
    fixture.launch.host.set_inventory(vec![
        json!({
            "terminal_id": old_terminal, "spawn_key": run_id,
            "host_terminal_id": "old-host-slot", "pgid": 42, "start_time": 1.0,
        }),
        json!({
            "terminal_id": replacement, "spawn_key": run_id,
            "host_terminal_id": "replacement-host-slot", "pgid": 43, "start_time": 1.0,
        }),
    ]);

    let reply = fixture
        .call(command(
            "stop-old-slot",
            "agent.stop_exact",
            json!({
                "run_id": run_id, "terminal_id": old_terminal,
                "expected_host_epoch": fake_gterm::EPOCH, "signal": "TERM",
            }),
        ))
        .await;

    ok(
        &reply,
        "stop-old-slot",
        json!({"status":"stopped","observed_host_epoch":fake_gterm::EPOCH}),
    );
    assert_eq!(host_methods(&fixture), ["kill"]);
    let requests = fixture.launch.host.requests();
    let kill = requests
        .iter()
        .find(|request| request["method"] == "kill")
        .context("old host slot receives a kill")?;
    assert_eq!(kill["host_terminal_id"], "old-host-slot");
    let state = persisted_state(&fixture.launch.agents.home)?;
    assert!(!state.cancelled.contains_key(&run_id));
    assert_eq!(
        state
            .runs
            .get(&run_id)
            .context("replacement run")?
            .terminal_id,
        replacement,
    );
    Ok(())
}

#[tokio::test]
async fn stop_exact_is_unproven_when_the_host_cannot_be_reached() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let run_id = uuid::Uuid::new_v4().to_string();
    let terminal_id = uuid::Uuid::new_v4().to_string();
    fixture.known(&run_id, &terminal_id).await?;
    fs::remove_file(fixture.launch.agents.home.join("gterm-control.sock"))?;

    let reply = fixture
        .call(command(
            "stop-unreachable",
            "agent.stop_exact",
            json!({
                "run_id": run_id, "terminal_id": terminal_id,
                "expected_host_epoch": fake_gterm::EPOCH, "signal": "TERM",
            }),
        ))
        .await;

    ok(
        &reply,
        "stop-unreachable",
        json!({"status":"unproven","observed_host_epoch":null}),
    );
    assert!(host_methods(&fixture).is_empty());
    Ok(())
}

async fn stop_exact_present(
    expected_epoch: Option<&str>,
    signal: &str,
    kill_outcome: fake_gterm::KillOutcome,
) -> Result<(Value, Vec<Value>)> {
    let fixture = CommandsFixture::new(false).await?;
    let run_id = uuid::Uuid::new_v4().to_string();
    let terminal_id = uuid::Uuid::new_v4().to_string();
    fixture.known(&run_id, &terminal_id).await?;
    fixture.launch.host.set_kill_outcome(kill_outcome);
    fixture.launch.host.set_inventory(vec![
        json!({
            "terminal_id": terminal_id, "spawn_key": uuid::Uuid::new_v4().to_string(),
            "host_terminal_id": "sibling-host-slot", "pgid": 42, "start_time": 1.0,
        }),
        json!({
            "terminal_id": terminal_id, "spawn_key": run_id,
            "host_terminal_id": "exact-host-slot", "pgid": 43, "start_time": 1.0,
        }),
    ]);
    let reply = fixture
        .call(command(
            "stop-present",
            "agent.stop_exact",
            json!({
                "run_id": run_id, "terminal_id": terminal_id,
                "expected_host_epoch": expected_epoch, "signal": signal,
            }),
        ))
        .await;

    let kills = fixture
        .launch
        .host
        .requests()
        .into_iter()
        .filter(|request| request["method"] == "kill")
        .collect();
    Ok((reply, kills))
}

struct AbortTask<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
async fn preparation_failures_report_exits() -> Result<()> {
    // Missing git base: workspace preparation fails before any host launch.
    let mut fixture = CommandsFixture::new(false).await?;
    fixture.launch.payload.workspace.base_branch = Some("no-such-base".into());
    ok(
        &fixture.call(fixture.spawn("prepare-failure")).await,
        "prepare-failure",
        json!({"accepted":true}),
    );
    fixture.exit(ExitReason::PrepareFailed, false).await?;
    assert!(
        !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn")
    );
    // Hold real workspace preparation, then advance the production 300s deadline.
    let fixture = CommandsFixture::new(true).await?;
    ok(
        &fixture.call(fixture.spawn("deadline")).await,
        "deadline",
        json!({"accepted":true}),
    );
    fixture.seed_entered().await;
    let state = persisted_state(&fixture.launch.agents.home)?;
    let workspace = state.runs[&fixture.launch.payload.run_id]
        .workspace
        .as_ref()
        .context("workspace")?
        .path
        .clone();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(301)).await;
    tokio::time::resume();
    fixture.exit(ExitReason::PrepareTimeout, false).await?;
    assert!(
        !workspace.exists(),
        "deadline removes the workspace it created"
    );
    // Reject host commit after preparation; created isolation must be removed,
    // while an existing/resumed workspace must remain with its owner.
    for reused in [false, true] {
        let mut fixture = CommandsFixture::new(false).await?;
        let expected = if reused {
            let path = fixture
                .launch
                .agents
                .home
                .join("worktrees")
                .join(PROJECT_ID)
                .join("existing");
            let source = PathBuf::from(&fixture.launch.payload.source_root);
            fs::create_dir_all(path.parent().context("worktree parent")?)?;
            // Existing-mode paths must be inside this project's owned worktrees.
            git(
                &source,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "existing",
                    path.to_str().context("workspace path")?,
                    "main",
                ],
            )?;
            fixture.launch.payload.workspace = existing_spawn(&path, "existing");
            path
        } else {
            fixture
                .launch
                .agents
                .home
                .join("worktrees")
                .join(PROJECT_ID)
                .join(&fixture.launch.payload.run_id)
        };
        fixture.launch.host.reject_next_commit();
        ok(
            &fixture.call(fixture.spawn("launch-failure")).await,
            "launch-failure",
            json!({"accepted":true}),
        );
        fixture.exit(ExitReason::LaunchFailed, false).await?;
        assert_eq!(
            expected.exists(),
            reused,
            "reused workspace ownership must survive failure"
        );
    }
    Ok(())
}

/// An interrupted project update stops a launch in a new worktree and in the checkout itself.
#[tokio::test]
async fn pending_project_recovery_refuses_the_launch() -> Result<()> {
    for mode in [SpawnMode::Worktree, SpawnMode::None] {
        let mut fixture = CommandsFixture::new(false).await?;
        if mode == SpawnMode::None {
            fixture.launch.payload.workspace = SpawnWorkspace {
                mode,
                path: None,
                branch_name: None,
                base_branch: None,
            };
        }
        pending_recovery(Path::new(&fixture.launch.payload.source_root))?;
        let id = fixture.launch.payload.run_id.clone();
        ok(
            &fixture.call(fixture.spawn("recovery")).await,
            "recovery",
            json!({"accepted":true}),
        );
        fixture
            .wait_state(|state| {
                state.exits.iter().any(|entry| entry.exit.run_id == id)
                    || state
                        .runs
                        .get(&id)
                        .is_some_and(|run| run.phase == RunPhase::Launched)
            })
            .await;
        assert_eq!(count(&fixture.launch.host, "spawn"), 0, "{mode:?}");
        fixture.exit(ExitReason::PrepareFailed, false).await?;
    }
    Ok(())
}

#[tokio::test]
async fn terminal_write_dispositions() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("write-run", "terminal").await?;
    ok(
        &fixture.call(write("write", "terminal", "hello")).await,
        "write",
        json!({}),
    );
    let requests = fixture.launch.host.requests();
    let sent = requests
        .iter()
        .find(|r| r["method"] == "write")
        .context("host write")?;
    assert_eq!(sent["host_terminal_id"], "host-terminal");
    assert_eq!(sent["kind"], "text");
    assert_eq!(written_text(sent), "hello");
    assert_eq!(sent["submit"], true);
    let count = requests.len();
    error(
        &fixture.call(write("unknown", "missing", "x")).await,
        "unknown",
        "not_found",
        "none",
    );
    assert_eq!(fixture.launch.host.requests().len(), count);
    fixture.launch.host.disconnect_next_write();
    error(
        &fixture
            .call(write("partial", "terminal", "may-have-arrived"))
            .await,
        "partial",
        "command_failed",
        "partial",
    );
    assert_eq!(
        fixture
            .launch
            .host
            .requests()
            .iter()
            .filter(|r| r["method"] == "write")
            .count(),
        2,
        "uncertain writes must not be replayed"
    );
    let CommandsFixture { launch, .. } = fixture;
    drop(launch.host);
    let reply = dispatch(
        launch.agents,
        Arc::new(launch.context),
        write("unavailable", "terminal", "x"),
    )
    .await;
    error(&reply, "unavailable", "command_failed", "none");
    Ok(())
}

#[tokio::test]
async fn same_run_commands_serialize() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("run-a", "a").await?;
    fixture.known("run-b", "b").await?;
    fixture.launch.host.pause_next_write();
    let first = tokio::spawn(dispatch(
        fixture.launch.agents.clone(),
        Arc::new(fixture.launch.context.clone()),
        write("first", "a", "first"),
    ));
    let mut first = AbortTask(first);
    tokio::select! {
        outcome = &mut first.0 => panic!("first command returned before reaching the host: {outcome:?}"),
        ready = tokio::time::timeout(WAIT, fixture.launch.host.wait_for_write()) => { ready?; }
    }
    let mut second = Box::pin(dispatch(
        fixture.launch.agents.clone(),
        Arc::new(fixture.launch.context.clone()),
        write("second", "a", "second"),
    ));
    assert!(
        futures_util::poll!(second.as_mut()).is_pending(),
        "same-run write must wait for first reply"
    );
    // A different run must complete while run-a's host call is deliberately held.
    ok(
        &fixture.call(write("other", "b", "other")).await,
        "other",
        json!({}),
    );
    assert!(
        !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "write" && written_text(r) == "second")
    );
    fixture.launch.host.release_write();
    ok(
        &tokio::time::timeout(WAIT, &mut first.0).await??,
        "first",
        json!({}),
    );
    ok(
        &tokio::time::timeout(WAIT, second).await?,
        "second",
        json!({}),
    );
    let writes: Vec<_> = fixture
        .launch
        .host
        .requests()
        .into_iter()
        .filter(|r| r["method"] == "write")
        .map(|r| written_text(&r))
        .collect();
    assert_eq!(writes, vec!["first", "other", "second"]);
    Ok(())
}

#[tokio::test]
async fn same_run_cancel_waits_for_write() -> Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- the held cancel must stay unfinished for a bounded window; absence of a reply cannot be awaited, and paused time would advance over the fake host's real socket I/O
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("run-a", "a").await?;
    fixture.launch.host.pause_next_write();
    let mut first = fixture.spawn_dispatch(write("first", "a", "first"));
    tokio::time::timeout(WAIT, fixture.launch.host.wait_for_write()).await?;
    let mut kill = fixture.spawn_dispatch(fixture.cancel("kill", "run-a", "KILL"));
    tokio::select! {
        outcome = &mut kill.0 => panic!("cancel returned before the same-run write: {outcome:?}"),
        () = tokio::time::sleep(Duration::from_millis(500)) => {}
    }
    assert!(
        !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "kill"),
        "kill must wait for the held write"
    );
    fixture.launch.host.release_write();
    ok(
        &tokio::time::timeout(WAIT, &mut first.0).await??,
        "first",
        json!({}),
    );
    ok(
        &tokio::time::timeout(WAIT, &mut kill.0).await??,
        "kill",
        json!({"stopped": true}),
    );
    assert_eq!(host_methods(&fixture), ["write", "kill"]);
    Ok(())
}

#[tokio::test]
async fn channel_orders_same_run_commands() -> Result<()> {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = CommandsFixture::new(false).await?;
    fixture.known("run-a", "a").await?;
    fixture.launch.host.pause_next_write();
    let mut socket = serve_duplex(&fixture, 64 * 1024).await;
    socket
        .send(Message::Text(
            write("first", "a", "first").to_string().into(),
        ))
        .await?;
    tokio::time::timeout(WAIT, fixture.launch.host.wait_for_write()).await?;
    socket
        .send(Message::Text(
            fixture.cancel("kill", "run-a", "KILL").to_string().into(),
        ))
        .await?;
    // Neither a reply nor a kill may leave while the earlier write is held.
    assert!(
        tokio::time::timeout(Duration::from_millis(500), next_reply(&mut socket))
            .await
            .is_err(),
        "no reply may pass the held write"
    );
    assert!(
        !host_methods(&fixture).iter().any(|method| method == "kill"),
        "kill must not pass the held write"
    );
    fixture.launch.host.release_write();
    ok(&next_reply(&mut socket).await?, "first", json!({}));
    ok(
        &next_reply(&mut socket).await?,
        "kill",
        json!({"stopped": true}),
    );
    assert_eq!(host_methods(&fixture), ["write", "kill"]);
    Ok(())
}

#[tokio::test]
async fn preparation_waits_for_acceptance_send() -> Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- preparation must stay unstarted for a bounded window while the acceptance is unread; absence cannot be awaited, and paused time would advance over the real duplex and seed child I/O
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = CommandsFixture::new(true).await?;
    let id = fixture.launch.payload.run_id.clone();
    // A 16-byte channel holds the acceptance reply until this peer reads it.
    let mut socket = serve_duplex(&fixture, 16).await;
    socket
        .send(Message::Text(fixture.spawn("spawn").to_string().into()))
        .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !fixture.ready.exists(),
        "preparation must not start before the acceptance is sent"
    );
    ok(
        &next_reply(&mut socket).await?,
        "spawn",
        json!({"accepted": true}),
    );
    fixture.seed_entered().await;
    fixture.release()?;
    fixture
        .wait_state(|state| {
            state
                .runs
                .get(&id)
                .is_some_and(|r| r.phase == RunPhase::Launched)
        })
        .await;
    Ok(())
}

#[tokio::test]
async fn blocked_policy_cancel_never_launches() -> Result<()> {
    let fixture = CommandsFixture::blocking_policy().await?;
    let id = fixture.launch.payload.run_id.clone();
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted": true}),
    );
    fixture.policy_entered().await;
    let workspace = workspace_path(&fixture, &id)?;
    let mut cancel = fixture.spawn_dispatch(fixture.cancel("cancel", &id, "TERM"));
    fixture
        .wait_state(|state| state.cancelled.contains_key(&id))
        .await;
    fixture.release_policy()?;
    ok(
        &tokio::time::timeout(WAIT, &mut cancel.0).await??,
        "cancel",
        json!({"stopped": true}),
    );
    fixture.exit(ExitReason::Cancelled, false).await?;
    assert!(!workspace.exists());
    assert!(
        !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn"),
        "a run cancelled during policy compile must never reach the host"
    );
    Ok(())
}

#[tokio::test]
async fn policy_stage_is_bounded_by_the_deadline() -> Result<()> {
    let fixture = CommandsFixture::blocking_policy().await?;
    let id = fixture.launch.payload.run_id.clone();
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted": true}),
    );
    fixture.policy_entered().await;
    let workspace = workspace_path(&fixture, &id)?;
    // The policy compile is still held when the 300 s preparation deadline passes.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(301)).await;
    tokio::time::resume();
    fixture.release_policy()?;
    fixture.exit(ExitReason::PrepareTimeout, false).await?;
    assert!(!workspace.exists());
    assert!(
        !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn"),
        "a timed-out run must never reach the host"
    );
    Ok(())
}

#[tokio::test]
async fn spawn_refuses_unmanaged_sandbox() -> Result<()> {
    for (enabled, backend, backend_name) in [
        (false, SandboxBackend::Srt, "srt"),
        (true, SandboxBackend::ProviderNative, "provider-native"),
    ] {
        let mut fixture = CommandsFixture::new(false).await?;
        fixture.launch.payload.sandbox.enabled = enabled;
        fixture.launch.payload.sandbox.backend = backend;
        // Managed-SRT refusal must take precedence over the cancel-record check.
        {
            let mut state = fixture.launch.agents.state.lock().await;
            state
                .cancelled
                .insert(fixture.launch.payload.run_id.clone(), u64::MAX);
            state.commit(&fixture.launch.agents.home, &fixture.launch.agents.changed)?;
        }
        let before = persisted_state(&fixture.launch.agents.home)?;
        let reply = fixture.call(fixture.spawn("sandbox")).await;
        error(&reply, "sandbox", "invalid_payload", "none");
        assert_eq!(
            reply["error"]["message"],
            format!(
                "spawn_agent requires managed SRT (enabled={}, backend={backend_name})",
                if enabled { "True" } else { "False" }
            )
        );
        assert_eq!(persisted_state(&fixture.launch.agents.home)?, before);
        assert!(!fixture.ready.exists());
        assert!(fixture.launch.host.requests().is_empty());
    }
    Ok(())
}

/// 2.7.8: a spawn waits for its run's earlier commands like any other command, while another
/// run's spawn is answered at once.
#[tokio::test]
async fn channel_orders_spawns_with_same_run_commands() -> Result<()> {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = CommandsFixture::new(true).await?;
    fixture.known("run-a", "a").await?;
    let same_run = |request: &str| {
        let mut frame = fixture.spawn(request);
        frame["payload"]["run_id"] = json!("run-a");
        frame
    };
    fixture.launch.host.pause_next_write();
    let mut socket = serve_duplex(&fixture, 64 * 1024).await;
    socket
        .send(Message::Text(
            write("first", "a", "first").to_string().into(),
        ))
        .await?;
    tokio::time::timeout(WAIT, fixture.launch.host.wait_for_write()).await?;
    for frame in [
        same_run("duplicate"),
        fixture.cancel("kill", "run-a", "KILL"),
        same_run("late"),
        fixture.spawn("other"),
    ] {
        socket.send(Message::Text(frame.to_string().into())).await?;
    }
    ok(
        &next_reply(&mut socket).await?,
        "other",
        json!({"accepted": true}),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), next_reply(&mut socket))
            .await
            .is_err(),
        "no run-a reply may pass the held write"
    );
    fixture.launch.host.release_write();
    ok(&next_reply(&mut socket).await?, "first", json!({}));
    ok(
        &next_reply(&mut socket).await?,
        "duplicate",
        json!({"accepted": true}),
    );
    ok(
        &next_reply(&mut socket).await?,
        "kill",
        json!({"stopped": true}),
    );
    error(&next_reply(&mut socket).await?, "late", "cancelled", "none");
    assert_eq!(host_methods(&fixture), ["write", "kill"]);
    Ok(())
}

/// 2.7.4: a cancel committed while the host's spawn reply is in flight aborts the prepared
/// child. The run never reaches `spawn_commit` and settles unlaunched.
#[tokio::test]
async fn cancel_during_host_spawn_never_commits() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let id = fixture.launch.payload.run_id.clone();
    fixture.launch.host.hold_next_reply("spawn");
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted": true}),
    );
    tokio::time::timeout(WAIT, fixture.launch.host.wait_for_held_reply("spawn")).await?;
    let workspace = workspace_path(&fixture, &id)?;
    let mut cancel = fixture.spawn_dispatch(fixture.cancel("cancel", &id, "TERM"));
    fixture
        .wait_state(|state| state.cancelled.contains_key(&id))
        .await;
    fixture.launch.host.release_held_reply("spawn");
    ok(
        &tokio::time::timeout(WAIT, &mut cancel.0).await??,
        "cancel",
        json!({"stopped": true}),
    );
    assert_eq!(
        launch_methods(&fixture),
        ["spawn", "kill"],
        "the prepared child is aborted, never committed"
    );
    fixture.exit(ExitReason::Cancelled, false).await?;
    assert!(!workspace.exists());
    Ok(())
}

/// 2.7.4: a cancel that lands while the host's commit reply is in flight does not undo the
/// commit. The host committed a live child, so the run is recorded as launched, the child is
/// aborted, and the tree stays for the run's completion owner.
#[tokio::test]
async fn cancel_during_host_commit_keeps_the_launched_tree() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let id = fixture.launch.payload.run_id.clone();
    fixture.launch.host.hold_next_reply("spawn_commit");
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted": true}),
    );
    tokio::time::timeout(
        WAIT,
        fixture.launch.host.wait_for_held_reply("spawn_commit"),
    )
    .await?;
    let workspace = workspace_path(&fixture, &id)?;
    let mut cancel = fixture.spawn_dispatch(fixture.cancel("cancel", &id, "TERM"));
    fixture
        .wait_state(|state| state.cancelled.contains_key(&id))
        .await;
    fixture.launch.host.release_held_reply("spawn_commit");
    ok(
        &tokio::time::timeout(WAIT, &mut cancel.0).await??,
        "cancel",
        json!({"stopped": true}),
    );
    {
        let state = persisted_state(&fixture.launch.agents.home)?;
        let run = state
            .runs
            .get(&id)
            .context("the committed child is recorded")?;
        // The exit may already have settled the run, so either launched phase is accepted.
        assert!(
            matches!(run.phase, RunPhase::Launched | RunPhase::Exited),
            "a commit that returned a child records the run as launched"
        );
        assert!(run.host_terminal_id.is_some());
    }
    // The run is launched now, so its exit is owned by the watcher, as in `cancel_launched_run`.
    let watcher = tokio::spawn({
        let agents = fixture.launch.agents.clone();
        async move { watch_exits(&agents).await }
    });
    let _watcher = AbortTask(watcher);
    tokio::time::timeout(WAIT, async {
        while !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "subscribe_events")
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    fixture.launch.host.terminal_exited()?;
    let exit = fixture.exit(ExitReason::Cancelled, true).await?;
    assert!(
        exit.workspace.is_some(),
        "a launched exit reports its tree for its completion owner"
    );
    assert!(
        workspace.exists(),
        "a seat's stop must never delete its worktree"
    );
    assert_eq!(launch_methods(&fixture), ["spawn", "spawn_commit", "kill"]);
    Ok(())
}

/// 2.7.2: an acceptance the hub never receives starts no preparation. The run is cancelled
/// and settles unlaunched, so a later spawn for it is refused.
#[tokio::test]
async fn launch_rollback_keeps_a_tree_another_remover_holds() -> Result<()> {
    use gobby_daemon::nodes::agents::{removal_lock::RemovalLock, workspace};
    let fixture = CommandsFixture::new(false).await?;
    let id = fixture.launch.payload.run_id.clone();
    fixture.launch.host.reject_next_commit();
    fixture.launch.host.hold_next_reply("spawn_commit");
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted": true}),
    );
    tokio::time::timeout(
        WAIT,
        fixture.launch.host.wait_for_held_reply("spawn_commit"),
    )
    .await?;
    let tree = workspace_path(&fixture, &id)?;
    // Another remover holds the tree while the refused commit's rollback runs.
    let held = RemovalLock::acquire(&tree)?.context("the tree is not locked yet")?;
    fixture.launch.host.release_held_reply("spawn_commit");
    fixture.exit(ExitReason::LaunchFailed, false).await?;
    assert!(
        tree.exists(),
        "a rollback that finds the tree locked keeps it"
    );
    assert!(
        persisted_state(&fixture.launch.agents.home)?
            .removals
            .contains_key(&id),
        "a busy rollback keeps the record queued for retry"
    );
    drop(held);
    // A child another test forks shares the lock's descriptor until it execs, so the release
    // can trail the drop; a busy retry keeps the record, as the next pass would.
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut retries = tokio::time::interval(Duration::from_millis(20));
        while tree.exists() {
            retries.tick().await;
            workspace::retry_removals(&fixture.launch.agents).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("the retry removes the rolled-back tree")??;
    assert!(
        !persisted_state(&fixture.launch.agents.home)?
            .removals
            .contains_key(&id)
    );
    Ok(())
}

#[tokio::test]
async fn lost_commit_reply_keeps_the_tree_a_refused_retry_cannot_erase() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let id = fixture.launch.payload.run_id.clone();
    // The commit may have launched the child before its reply was lost.
    fixture.launch.host.lose_next_commit_reply();
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted": true}),
    );
    let exit = fixture.exit(ExitReason::LaunchFailed, true).await?;
    let tree = workspace_path(&fixture, &id)?;
    assert!(
        exit.workspace.is_some(),
        "an unknown commit outcome reports its tree for the completion owner"
    );
    assert!(
        tree.exists(),
        "an unknown commit outcome never removes the tree"
    );
    assert!(
        !persisted_state(&fixture.launch.agents.home)?
            .removals
            .contains_key(&id),
        "an unknown commit outcome queues no removal"
    );
    Ok(())
}

#[tokio::test]
async fn lost_commit_reply_then_cancel_keeps_the_tree() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    let id = fixture.launch.payload.run_id.clone();
    // The first commit may have launched the child before its reply was lost. The cancel lands
    // during the client's wait, so the retry is stopped before it sends anything.
    fixture.launch.host.lose_next_commit_reply();
    ok(
        &fixture.call(fixture.spawn("spawn")).await,
        "spawn",
        json!({"accepted": true}),
    );
    tokio::time::timeout(WAIT, async {
        while !fixture
            .launch
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn_commit")
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let workspace = workspace_path(&fixture, &id)?;
    let mut cancel = fixture.spawn_dispatch(fixture.cancel("cancel", &id, "TERM"));
    fixture
        .wait_state(|state| state.cancelled.contains_key(&id))
        .await;
    let exit = fixture.exit(ExitReason::Cancelled, true).await?;
    ok(
        &tokio::time::timeout(WAIT, &mut cancel.0).await??,
        "cancel",
        json!({"stopped": true}),
    );
    assert!(
        exit.workspace.is_some(),
        "an unknown commit outcome reports its tree even when a cancel stops the retry"
    );
    assert!(
        workspace.exists(),
        "a cancel never removes a tree a lost commit may have launched"
    );
    assert!(
        !persisted_state(&fixture.launch.agents.home)?
            .removals
            .contains_key(&id),
        "an unknown commit outcome queues no removal"
    );
    Ok(())
}

#[tokio::test]
async fn undelivered_acceptance_cancels_the_run() -> Result<()> {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = CommandsFixture::new(true).await?;
    let id = fixture.launch.payload.run_id.clone();
    // A 16-byte channel holds the acceptance until this peer reads it, and it never does.
    let mut socket = serve_duplex(&fixture, 16).await;
    socket
        .send(Message::Text(fixture.spawn("spawn").to_string().into()))
        .await?;
    fixture
        .wait_state(|state| state.runs.contains_key(&id))
        .await;
    drop(socket);
    assert_unprepared_cancel(&fixture).await?;
    error(
        &fixture.call(fixture.spawn("retry")).await,
        "retry",
        "cancelled",
        "none",
    );
    Ok(())
}

/// 2.7.2: an acceptance still unread when the channel's idle bound expires is undelivered.
#[tokio::test]
async fn unread_acceptance_times_out_and_cancels_the_run() -> Result<()> {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let fixture = CommandsFixture::new(true).await?;
    // Transfer the request before the idle clock can expire under scheduler load.
    // Only the duplex is active here; resume real time before waiting on state I/O.
    tokio::time::pause();
    let mut socket = serve_duplex_for(&fixture, 16, Duration::from_secs(1)).await;
    socket
        .send(Message::Text(fixture.spawn("spawn").to_string().into()))
        .await?;
    tokio::time::resume();
    // The peer stays connected but never reads, so the send outlives the idle bound.
    assert_unprepared_cancel(&fixture).await?;
    drop(socket);
    Ok(())
}

/// Waits until the run either settles or starts preparing, then requires the settled outcome:
/// a durable cancel, an unlaunched `cancelled` exit, and no preparation or host request.
async fn assert_unprepared_cancel(fixture: &CommandsFixture) -> Result<()> {
    let id = &fixture.launch.payload.run_id;
    fixture
        .wait_state(|state| {
            state.exits.iter().any(|entry| &entry.exit.run_id == id)
                || state
                    .runs
                    .get(id)
                    .is_some_and(|run| run.workspace.is_some())
        })
        .await;
    let state = persisted_state(&fixture.launch.agents.home)?;
    assert!(
        !state.runs.contains_key(id),
        "an undelivered acceptance must not leave the run preparing"
    );
    assert!(state.cancelled.contains_key(id));
    fixture.exit(ExitReason::Cancelled, false).await?;
    assert!(!fixture.ready.exists());
    assert!(fixture.launch.host.requests().is_empty());
    Ok(())
}

// #26170: a remote attention answer carries the prompt identity it answers. The node checks
// the live pane against it under the run's write turn and types nothing on a changed prompt.
// Digests come from Python's recorded `_pane_fingerprint` vectors
// (`src/gobby/agents/prompt_detector.py:332-336`,
// `tests/contracts/turn_attention/cases/fingerprint.json`).

const ATTENTION_ID: &str = "synthetic-attention";
/// Python's digest for the pane `synthetic line` (case `pane_fingerprint_line_window`).
const PROMPT_PANE: &str = "synthetic line";
const PROMPT_DIGEST: &str = "bc2fa8420cc08c582696451cf8937a11e5f1b1cdcb943b1d4482f145c8408cf6";
/// A later pane whose digest differs (the same case's `twelve_lines` step).
const MOVED_PANE: &str = "line 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\nline 10\nline 11\nline 12\nline 13";

fn answer(request: &str, terminal: &str, data: &str, fingerprint: &str) -> Value {
    command(
        request,
        "terminal.write",
        json!({"terminal_id":terminal,"kind":"text","data":data,"submit":true,
            "attention_id":ATTENTION_ID,"fingerprint":fingerprint}),
    )
}

fn count(host: &fake_gterm::FakeGterm, method: &str) -> usize {
    host.requests()
        .iter()
        .filter(|request| request["method"] == method)
        .count()
}

#[tokio::test]
async fn remote_attention_answer_refuses_a_changed_prompt_without_writing() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("attention-run", "terminal").await?;
    let host = &fixture.launch.host;
    host.set_pane(MOVED_PANE);
    error(
        &fixture
            .call(answer("moved", "terminal", "1", PROMPT_DIGEST))
            .await,
        "moved",
        "prompt_changed",
        "none",
    );
    assert_eq!(count(host, "snapshot"), 1, "the live pane is captured once");
    assert_eq!(
        count(host, "write"),
        0,
        "a changed prompt receives zero bytes"
    );
    Ok(())
}

#[tokio::test]
async fn remote_attention_answer_writes_once_when_the_prompt_is_unchanged() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("attention-run", "terminal").await?;
    let host = &fixture.launch.host;
    host.set_pane(PROMPT_PANE);
    ok(
        &fixture
            .call(answer("current", "terminal", "1", PROMPT_DIGEST))
            .await,
        "current",
        json!({}),
    );
    let requests = host.requests();
    let methods: Vec<_> = requests
        .iter()
        .filter_map(|request| request["method"].as_str())
        .filter(|method| matches!(*method, "snapshot" | "write"))
        .collect();
    assert_eq!(
        methods,
        ["snapshot", "write"],
        "capture precedes the one write"
    );
    let sent = requests
        .iter()
        .find(|request| request["method"] == "write")
        .context("host write")?;
    assert_eq!(sent["host_terminal_id"], "host-terminal");
    assert_eq!(written_text(sent), "1");
    assert_eq!(sent["submit"], true);
    Ok(())
}

#[tokio::test]
async fn unguarded_writes_never_capture_the_pane() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("plain-run", "terminal").await?;
    let host = &fixture.launch.host;
    host.set_pane(MOVED_PANE);
    ok(
        &fixture.call(write("plain", "terminal", "hello")).await,
        "plain",
        json!({}),
    );
    assert_eq!(count(host, "snapshot"), 0);
    assert_eq!(count(host, "write"), 1);
    Ok(())
}

#[tokio::test]
async fn a_partial_or_malformed_prompt_identity_is_refused_before_any_host_call() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("attention-run", "terminal").await?;
    let host = &fixture.launch.host;
    host.set_pane(PROMPT_PANE);
    let base = json!({"terminal_id":"terminal","kind":"text","data":"1","submit":true});
    let identities = [
        json!({"attention_id": ATTENTION_ID}),
        json!({"fingerprint": PROMPT_DIGEST}),
        json!({"attention_id": ATTENTION_ID, "fingerprint": PROMPT_DIGEST.to_uppercase()}),
        json!({"attention_id": ATTENTION_ID, "fingerprint": &PROMPT_DIGEST[1..]}),
        json!({"attention_id": "", "fingerprint": PROMPT_DIGEST}),
        json!({"attention_id": ATTENTION_ID, "fingerprint": null}),
    ];
    for (index, identity) in identities.into_iter().enumerate() {
        let mut payload = base.clone();
        for (key, value) in identity.as_object().context("identity object")? {
            payload[key] = value.clone();
        }
        let request = format!("malformed-{index}");
        error(
            &fixture
                .call(command(&request, "terminal.write", payload))
                .await,
            &request,
            "invalid_payload",
            "none",
        );
    }
    assert!(host.requests().is_empty(), "no capture and no write");
    Ok(())
}

#[tokio::test]
async fn a_failed_pane_capture_refuses_the_answer_without_writing() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("attention-run", "terminal").await?;
    let host = &fixture.launch.host;
    host.set_pane(PROMPT_PANE);
    host.refuse_snapshots();
    error(
        &fixture
            .call(answer("blind", "terminal", "1", PROMPT_DIGEST))
            .await,
        "blind",
        "command_failed",
        "none",
    );
    assert_eq!(
        count(host, "write"),
        0,
        "an unverified prompt receives zero bytes"
    );
    Ok(())
}

#[tokio::test]
async fn capture_and_write_hold_one_turn_so_a_second_answer_sees_the_moved_prompt() -> Result<()> {
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("attention-run", "terminal").await?;
    let host = &fixture.launch.host;
    host.set_pane(PROMPT_PANE);
    host.pause_next_snapshot_reply();
    host.pause_next_write();
    let first = tokio::spawn(dispatch(
        fixture.launch.agents.clone(),
        Arc::new(fixture.launch.context.clone()),
        answer("first", "terminal", "1", PROMPT_DIGEST),
    ));
    tokio::time::timeout(WAIT, host.wait_for_requests("snapshot", 1)).await?;
    // Both answers name the prompt on screen when they arrive.
    let second = tokio::spawn(dispatch(
        fixture.launch.agents.clone(),
        Arc::new(fixture.launch.context.clone()),
        answer("second", "terminal", "2", PROMPT_DIGEST),
    ));
    host.release_snapshot_reply();
    tokio::time::timeout(WAIT, host.wait_for_write()).await?;
    // The first answer reached the pane, and the agent moved on to its next prompt.
    host.set_pane(MOVED_PANE);
    host.release_write();
    ok(
        &tokio::time::timeout(WAIT, first).await??,
        "first",
        json!({}),
    );
    error(
        &tokio::time::timeout(WAIT, second).await??,
        "second",
        "prompt_changed",
        "none",
    );
    let methods: Vec<_> = host
        .requests()
        .iter()
        .filter_map(|request| request["method"].as_str().map(str::to_owned))
        .filter(|method| matches!(method.as_str(), "snapshot" | "write"))
        .collect();
    assert_eq!(
        methods,
        ["snapshot", "write", "snapshot"],
        "the second capture waits for the first answer's write"
    );
    Ok(())
}

#[tokio::test]
async fn the_node_accepts_every_recorded_python_pane_fingerprint() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/turn_attention/cases/fingerprint.json"
    ))?;
    let fixture = CommandsFixture::new(false).await?;
    fixture.known("attention-run", "terminal").await?;
    let host = &fixture.launch.host;
    let mut replayed = 0;
    for case in corpus["cases"].as_array().context("fingerprint cases")? {
        let steps = case["steps"].as_array().context("case steps")?;
        let recorded = case["expect"]["steps"]
            .as_array()
            .context("recorded steps")?;
        assert_eq!(steps.len(), recorded.len(), "{}", case["id"]);
        for (step, expect) in steps.iter().zip(recorded) {
            assert_eq!(step["op"], "pane_fingerprint");
            let text = step["text"].as_str().context("pane text")?;
            let digest = expect["result"].as_str().context("recorded digest")?;
            host.set_pane(text);
            let request = format!(
                "{}-{}",
                case["id"].as_str().context("case id")?,
                step["label"].as_str().context("step label")?
            );
            ok(
                &fixture
                    .call(answer(&request, "terminal", "y", digest))
                    .await,
                &request,
                json!({}),
            );
            replayed += 1;
        }
    }
    assert!(
        replayed >= 13,
        "every recorded step replays, got {replayed}"
    );
    assert_eq!(count(host, "write"), replayed);
    Ok(())
}
