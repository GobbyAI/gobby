use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_chat::hosts::ProviderHost;
use gobby_chat::hosts::claude::Host;
use gobby_chat::hosts::claude::ports::{
    ClaudePort, ClaudeProcess, Paged, PreparedModel, StagedContext,
};
use gobby_chat::hosts::launch::{LaunchHistory, ProviderLaunch, SandboxPolicy, SandboxSnapshot};
use gobby_chat::ws_config::ChatMode;
use gobby_chat::ws_turn::{TurnIdentity, TurnRequest};
use gobby_core::postgres_pool::{FenceCapture, Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::watch;

use super::super::{
    monitor,
    paths::{expand_user, resolve_nonstrict, subtree_prefix},
    tables::SRT_DEFAULT_WRITE_PATHS,
    verify::SRT_RELEASE,
};
use super::*;
use crate::chat_hosts::claude::ClaudeChatPort;
use crate::sessions_ports::PoolContextOverridesRead;
use crate::sessions_windows::AiModelWindows;

/// The libtest executable cannot dispatch the daemon's child watchdog.
struct FixturePort {
    port: ClaudeChatPort,
    watchdog: PathBuf,
}

impl ClaudePort for FixturePort {
    fn process<'a>(
        &'a self,
        target: &'a TurnIdentity,
        launch: &'a ProviderLaunch,
    ) -> BoxFut<'a, Result<ClaudeProcess, String>> {
        Box::pin(async move {
            let mut process = self.port.process(target, launch).await?;
            process.supervisor.executable.clone_from(&self.watchdog);
            Ok(process)
        })
    }

    fn history<'a>(
        &'a self,
        target: &'a TurnIdentity,
        source_session_id: Option<&'a str>,
    ) -> BoxFut<'a, LaunchHistory> {
        self.port.history(target, source_session_id)
    }

    fn deliverable(&self, text: &str) -> bool {
        self.port.deliverable(text)
    }

    fn lease(&self) -> Result<FenceCapture, String> {
        self.port.lease()
    }

    fn page<'a>(
        &'a self,
        target: &'a TurnIdentity,
        staged: Option<&'a StagedContext>,
        owed: &'a [Value],
        parts: Vec<String>,
    ) -> BoxFut<'a, Result<Paged, String>> {
        self.port.page(target, staged, owed, parts)
    }

    fn commit<'a>(
        &'a self,
        target: &'a TurnIdentity,
        lease: &'a FenceCapture,
        staged: &'a StagedContext,
    ) -> BoxFut<'a, Result<(), String>> {
        self.port.commit(target, lease, staged)
    }

    fn transcript<'a>(
        &'a self,
        target: &'a TurnIdentity,
        provider_session_id: &'a str,
        path: &'a Path,
    ) -> BoxFut<'a, Result<(), String>> {
        self.port.transcript(target, provider_session_id, path)
    }

    fn prepare<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<PreparedModel, String>> {
        self.port.prepare(target, model)
    }

    fn endpoint_identity(&self, model: &str) -> Option<u64> {
        self.port.endpoint_identity(model)
    }

    fn context_window<'a>(&'a self, model: &'a PreparedModel) -> BoxFut<'a, Option<u64>> {
        self.port.context_window(model)
    }
}

const ENDPOINT_HOST: &str = "192.168.1.10";
const ENDPOINT_KEY: &str = "synthetic-endpoint-key";
const CLIENT_PASSPHRASE: &str = "synthetic-srt-client-passphrase";

struct NoIo;

impl AiHost for NoIo {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("the fixture never dials an endpoint")
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the fixture never runs an AI command")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

impl SecretSource for NoIo {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the fixture uses an inline synthetic key")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("the fixture uses an inline synthetic key")
    }
}

fn fixture_ai() -> Result<Arc<AiState>> {
    let document = serde_json::from_value(json!({
        "desired_values": {},
        "active_values": {
            "ai.generation.endpoints.fixture.api_base": format!("http://{ENDPOINT_HOST}:9123/v1"),
            "ai.generation.endpoints.fixture.protocol": "openai-compatible",
            "ai.generation.endpoints.fixture.model": "served",
            "ai.generation.endpoints.fixture.api_key": ENDPOINT_KEY,
        },
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    }))?;
    let active = ActiveState {
        revision: 1,
        document,
    };
    let snapshot = AiConfigSnapshot::from_active(active, "claude-srt-fixture")
        .map_err(|error| anyhow::anyhow!("fixture configuration: {error:?}"))?;
    let (_, config) = watch::channel(Some(Arc::new(snapshot)));
    Ok(AiState::with_serve_pool(
        config,
        Arc::new(NoIo),
        Arc::new(NoIo),
        None,
    ))
}

fn program(path: &Path, script: &str) -> Result<()> {
    fs::write(path, script)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[tokio::test]
async fn enabled_sandbox_renders_owned_claude_settings_with_protected_paths() -> Result<()> {
    let watchdog = std::env::var_os("GOBBY_CODE_INDEX_TEST_WATCHDOG")
        .filter(|path| !path.is_empty())
        .context("set GOBBY_CODE_INDEX_TEST_WATCHDOG to the candidate gdaemon executable")?;
    let watchdog = PathBuf::from(watchdog)
        .canonicalize()
        .context("resolve the candidate gdaemon watchdog executable")?;
    let temporary = tempfile::Builder::new()
        .prefix("gobby-chat-")
        .tempdir_in("/tmp")?;
    let root = temporary.path().canonicalize()?;
    let gobby_home = root.join("g");
    let home = root.join("home");
    let bin = root.join("bin");
    let cwd = root.join("workspace");
    let fixture_srt = root.join("trusted-srt");
    for dir in [&home, &bin, &cwd, &fixture_srt, &gobby_home.join("bin")] {
        fs::create_dir_all(dir)?;
    }
    program(&bin.join("claude"), CLAUDE_CHILD)?;
    program(&gobby_home.join("bin/gmcp"), "#!/bin/sh\nexit 1\n")?;
    program(&fixture_srt.join("node"), SRT_CHILD)?;
    let mut sandbox = ChatSandbox::new(home.clone(), gobby_home.clone(), root, Vec::new());
    sandbox.fixture_installation = Some(runtime::SrtInstallation {
        root: fixture_srt.clone(),
        node: fixture_srt.join("node"),
        runner: fixture_srt.join("runner.mjs"),
    });
    let pool = Arc::new(Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-claude-srt-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let port = ClaudeChatPort {
        pool: pool.clone(),
        status: Arc::new(|_| {}),
        machine_id: Uuid::new_v4(),
        gobby_home: gobby_home.clone(),
        sandbox: Arc::new(sandbox),
        ambient: BTreeMap::from([
            ("PATH".into(), paths::text(&bin)),
            ("HOME".into(), paths::text(&home)),
            (
                "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE".into(),
                CLIENT_PASSPHRASE.into(),
            ),
        ]),
        windows: Arc::new(AiModelWindows::new(pool.clone(), None)),
        overrides: Arc::new(PoolContextOverridesRead::new(pool)),
        ai: fixture_ai()?,
    };
    let pattern = cwd.join("cache/**/*.txt");
    let child_path = cwd.join("local-cache");
    let policy = json!({
        "enabled": true,
        "backend": "srt",
        "mode": "permissive",
        "allow_network": false,
        "extra_read_paths": [],
        "extra_write_paths": [&pattern, &child_path],
        "extra_deny_read_paths": [],
        "extra_deny_write_paths": [],
        "allowed_domains": ["models.example.test"],
        "denied_domains": [],
        "allow_git_network": false,
        "allow_package_registries": false,
        "allow_unix_sockets": [],
    });
    let launch = |policy| ProviderLaunch {
        cwd: cwd.clone(),
        workspace_generation: 1,
        model: Some("endpoint:fixture".into()),
        reasoning_effort: None,
        permission_mode: ChatMode::Normal,
        sandbox: SandboxSnapshot {
            policy_hash: "fixture".into(),
            policy: SandboxPolicy::Enabled(policy),
        },
        daemon_port: 1,
        websocket_port: 2,
        provider_resume_id: None,
        session_ref: Some("#7".into()),
        source_session_id: None,
        history: LaunchHistory::None,
        system_prompt_override: None,
        agy_hook_proof: None,
    };
    let request = TurnRequest {
        target: TurnIdentity {
            conversation_id: "conversation".into(),
            project_id: "project-id".into(),
            session_id: "session-id".into(),
        },
        request_id: "sandbox-start".into(),
        message_id: None,
        provider: None,
        model: None,
        content: String::new(),
        content_blocks: vec![],
        pending: None,
        live_config: None,
        injected_context: None,
    };
    let process = port
        .process(&request.target, &launch(policy.clone()))
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(
        process.settings.is_none(),
        "enabled SRT must not depend on Claude settings"
    );
    assert!(
        process
            .parent_env
            .get(std::ffi::OsStr::new("CLAUDE_CODE_CLIENT_KEY_PASSPHRASE"))
            .is_some_and(|value| value == CLIENT_PASSPHRASE),
        "the passphrase is present in the Claude process environment"
    );
    drop(process);
    let host = Host::new(Arc::new(FixturePort { port, watchdog }));

    // Use the real monitor probe, with a scoped fixture socket and no child monitor.
    let monitor = if cfg!(target_os = "macos") {
        let directory = monitor::socket_directory(&gobby_home, &BTreeMap::new());
        fs::create_dir_all(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let digest = SRT_RELEASE.runner_sha256;
        let listener = UnixListener::bind(directory.join(format!("v-{}", &digest[..12])))?;
        Some(tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let mut probe = String::new();
                if stream.read_line(&mut probe).await.is_ok() {
                    let reply = json!({"ready": true, "identity": digest}).to_string();
                    let _ = stream.write_all(format!("{reply}\n").as_bytes()).await;
                }
            }
        }))
    } else {
        None
    };
    host.start(&request, launch(policy.clone()))
        .await
        .map_err(anyhow::Error::msg)?;
    host.stop(&request.target)
        .await
        .map_err(anyhow::Error::msg)?;

    let output = cwd.join("srt-settings.json");
    let settings: Value = serde_json::from_slice(&fs::read(&output)?)?;
    let filesystem = &settings["filesystem"];
    for write in [&pattern, &child_path] {
        assert_list_path(&filesystem["allowWrite"], write, false)?;
    }
    let write_grants: Vec<_> = filesystem["allowWrite"]
        .as_array()
        .context("rendered write grants")?
        .iter()
        .filter_map(Value::as_str)
        .chain(SRT_DEFAULT_WRITE_PATHS.iter().copied())
        .flat_map(|grant| {
            let literal = expand_user(&subtree_prefix(grant), &home);
            let real = resolve_nonstrict(&literal);
            [literal, real]
        })
        .collect();
    for protected in [
        "bootstrap.yaml",
        ".secret_kek",
        "grants",
        "tools/srt",
        "break_glass",
        ".break_glass-staging",
        "session-credentials",
        "capability_signing_key",
        ".capability_signing_key-staging",
        "gcode-runtime",
        "runtime/managed-executions",
    ] {
        let path = gobby_home.join(protected);
        assert_list_path(&filesystem["denyRead"], &path, true)?;
        // SRT denies writes outside every grant, even without an explicit deny.
        let real = resolve_nonstrict(&path);
        if write_grants.iter().any(|grant| {
            [&path, &real]
                .into_iter()
                .any(|path| path.starts_with(grant) || grant.starts_with(path))
        }) {
            assert_list_path(&filesystem["denyWrite"], &path, true)?;
        }
    }
    let network = &settings["network"];
    assert_eq!(network["strictAllowlist"], true);
    let allowed = network["allowedDomains"]
        .as_array()
        .context("network allowlist")?;
    assert!(allowed.contains(&json!(ENDPOINT_HOST)));
    assert!(allowed.contains(&json!("models.example.test")));
    assert!(!allowed.contains(&json!("*")));
    let credentials = settings["credentials"]["envVars"]
        .as_array()
        .context("credential rules")?;
    let token = credentials
        .iter()
        .find(|entry| entry["name"] == "ANTHROPIC_AUTH_TOKEN")
        .context("masked endpoint key")?;
    assert_eq!(token["injectHosts"], json!([ENDPOINT_HOST]));
    assert_eq!(settings["credentials"]["allowPlaintextInject"], false);
    let rendered = settings.to_string();
    assert!(!rendered.contains(ENDPOINT_KEY));
    assert!(!rendered.contains(CLIENT_PASSPHRASE));

    fs::remove_file(&output)?;
    let mut unsafe_grant = policy.clone();
    unsafe_grant["extra_read_paths"] = json!([gobby_home.join("bootstrap.yaml")]);
    assert!(host.start(&request, launch(unsafe_grant)).await.is_err());
    assert!(!output.exists());
    program(&fixture_srt.join("node"), "#!/bin/sh\nexit 1\n")?;
    assert!(host.start(&request, launch(policy)).await.is_err());
    assert!(!output.exists());
    if let Some(monitor) = monitor {
        monitor.abort();
        let _ = monitor.await;
    }
    Ok(())
}

fn assert_list_path(list: &Value, path: &Path, permit_parent: bool) -> Result<()> {
    let entries = list.as_array().context("rendered path list")?;
    assert!(
        entries.iter().filter_map(Value::as_str).any(|entry| {
            let entry = Path::new(entry);
            entry == path || (permit_parent && entry != Path::new("/") && path.starts_with(entry))
        }),
        "{list} must cover {}",
        path.display()
    );
    Ok(())
}

const SRT_CHILD: &str = r#"#!/bin/sh
shift
settings=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --preflight) exit 0 ;;
        --settings) settings=$2; shift 2 ;;
        --violations) shift 2 ;;
        --) shift; break ;;
        *) exit 2 ;;
    esac
done
[ -f "$settings" ] || exit 3
if [ "$2" != "-v" ]; then
    /bin/cp "$settings" ./srt-settings.json || exit 4
fi
exec "$@"
"#;

const CLAUDE_CHILD: &str = r#"#!/bin/sh
if [ "$1" = "--version" ] || [ "$1" = "-v" ]; then
    printf '%s\n' '2.1.0 (Claude Code)'
    exit 0
fi
IFS= read -r frame || exit 1
id=${frame#*\"request_id\":\"}
id=${id%%\"*}
case "$id" in ''|*[!a-zA-Z0-9_]*) exit 1 ;; esac
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
while IFS= read -r frame; do :; done
"#;
