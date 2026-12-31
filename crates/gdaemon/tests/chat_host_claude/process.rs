//! The inputs of one Claude process: program, environment, prompt, MCP server and refusals.
use std::ffi::OsString;
use std::os::unix::fs::symlink;

use gobby_ai::llm::endpoint_prepare::{CREDENTIAL, MODEL_NAME, REMOVED, SELECTOR, UNKNOWN};
use gobby_chat::hosts::claude::ports::{ClaudePort, ClaudeProcess};
use gobby_chat::hosts::launch::{LaunchHistory, ProviderLaunch, SandboxPolicy, SandboxSnapshot};
use gobby_chat::ws_config::ChatMode;
use gobby_core::acp::ChildEnvironment;
use gobby_daemon::chat_hosts::claude::{NO_CLI, NO_ENDPOINT_KEY, NO_FOLDER, NO_GMCP};
use serde_json::json;

use super::endpoint::{BASE, Endpoints, KEY, LOCKED, LOST};
use super::*;

/// A daemon folder with a CLI, the managed helper and a workspace.
struct Files {
    port: ClaudeChatPort,
    target: TurnIdentity,
    root: TempDir,
}

impl Files {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        program(&root.path().join("bin/claude"))?;
        program(&root.path().join("other-gobby-home/bin/gmcp"))?;
        fs::create_dir(root.path().join("workspace"))?;
        Ok(Self {
            port: port(root.path(), no_database()?, Uuid::new_v4()),
            target: TurnIdentity {
                conversation_id: "conversation".into(),
                project_id: "project-id".into(),
                session_id: "session-id".into(),
            },
            root,
        })
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }

    fn launch(&self) -> ProviderLaunch {
        launch(self.at("workspace"))
    }

    fn launch_on(&self, model: &str) -> ProviderLaunch {
        ProviderLaunch {
            model: Some(model.into()),
            ..self.launch()
        }
    }

    async fn start(&self, launch: &ProviderLaunch) -> Result<ClaudeProcess, String> {
        self.port.process(&self.target, launch).await
    }

    async fn started(&self) -> Result<ClaudeProcess> {
        self.start(&self.launch()).await.map_err(anyhow::Error::msg)
    }

    async fn refusal(&self, launch: &ProviderLaunch) -> Option<String> {
        self.start(launch).await.err()
    }

    /// The plain launch is refused with this text.
    async fn refuses(&self, text: &str) {
        let refusal = self.refusal(&self.launch()).await;
        assert_eq!(refusal.as_deref(), Some(text));
    }

    fn ambient(&mut self, name: &str, value: &str) {
        self.port.ambient.insert(name.into(), value.into());
    }
}

pub(super) fn launch(cwd: PathBuf) -> ProviderLaunch {
    ProviderLaunch {
        cwd,
        workspace_generation: 1,
        model: Some("claude-fixture".into()),
        reasoning_effort: None,
        permission_mode: ChatMode::Normal,
        sandbox: SandboxSnapshot {
            policy_hash: String::new(),
            policy: SandboxPolicy::Disabled,
        },
        daemon_port: 1,
        websocket_port: 2,
        provider_resume_id: None,
        session_ref: Some("#7".into()),
        source_session_id: None,
        history: LaunchHistory::None,
        system_prompt_override: None,
        agy_hook_proof: None,
    }
}

/// The environment of the child, layered as the host layers it.
fn child(process: &ClaudeProcess) -> BTreeMap<String, String> {
    let mut env: ChildEnvironment = process.parent_env.clone();
    env.extend(process.env_overrides.clone());
    env.extend(process.required_env.clone());
    let text = |value: OsString| value.into_string().expect("fixture text");
    env.into_iter()
        .map(|(name, value)| (text(name), text(value)))
        .collect()
}

#[tokio::test]
async fn cli_missing_refuses() -> Result<()> {
    let files = Files::new()?;
    let cli = files.at("bin/claude");
    assert_eq!(files.started().await?.cli_path, cli);

    fs::set_permissions(&cli, fs::Permissions::from_mode(0o644))?;
    files.refuses(NO_CLI).await;
    fs::remove_file(&cli)?;
    files.refuses(NO_CLI).await;
    Ok(())
}

#[tokio::test]
async fn cli_symlink_is_kept() -> Result<()> {
    let files = Files::new()?;
    let cli = files.at("bin/claude");
    fs::rename(&cli, files.at("versioned-claude"))?;
    symlink(files.at("versioned-claude"), &cli)?;
    assert_eq!(files.started().await?.cli_path, cli);
    Ok(())
}

#[tokio::test]
async fn a_relative_or_empty_path_entry_supplies_nothing() -> Result<()> {
    let mut files = Files::new()?;
    let bin = files.at("bin").display().to_string();
    // The same folder, named from the working directory of this process.
    let up = "../".repeat(std::env::current_dir()?.components().count());
    let relative = format!("{up}{}", bin.trim_start_matches('/'));
    assert!(Path::new(&relative).join("claude").is_file());

    files.ambient("PATH", &format!(":{relative}::"));
    files.refuses(NO_CLI).await;

    files.ambient("PATH", &format!(":{relative}:/fixture/none:{bin}:"));
    let process = files.started().await?;
    assert_eq!(process.cli_path, files.at("bin/claude"));
    assert_eq!(child(&process)["PATH"], format!("/fixture/none:{bin}"));
    Ok(())
}

#[tokio::test]
async fn a_relative_or_missing_folder_refuses() -> Result<()> {
    let files = Files::new()?;
    files.started().await?;
    for folder in [
        PathBuf::from("src"),
        PathBuf::new(),
        files.at("missing"),
        files.at("bin/claude"),
    ] {
        let mut launch = files.launch();
        launch.cwd = folder.clone();
        let refusal = files.refusal(&launch).await;
        assert_eq!(refusal.as_deref(), Some(NO_FOLDER), "{folder:?}");
    }
    Ok(())
}

#[tokio::test]
async fn prompt_text_equals_python() -> Result<()> {
    let files = Files::new()?;
    let folder = files.at("workspace").display().to_string();
    let environment = |session: &str| {
        format!(
            "\n\n## Environment\n- Working directory: {folder}\n\
             - Session ID: {session} (use for session_id params in MCP tools)\n\
             - Project ID: project-id\n"
        )
    };
    let fallback = "You are Gobby, a helpful AI coding assistant.";
    for (text, session_ref, base, session) in [
        (None, Some("#7"), fallback, "#7"),
        (None, None, fallback, "session-id"),
        (None, Some(""), fallback, "session-id"),
        (Some(""), Some("#7"), fallback, "#7"),
        (Some("Override."), Some("#7"), "Override.", "#7"),
    ] {
        let mut launch = files.launch();
        launch.system_prompt_override = text.map(str::to_owned);
        launch.session_ref = session_ref.map(str::to_owned);
        let process = files.start(&launch).await.map_err(anyhow::Error::msg)?;
        assert_eq!(
            process.system_prompt,
            format!("{base}{}", environment(session))
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_resumed_chat_has_no_prompt() -> Result<()> {
    let files = Files::new()?;
    let mut launch = files.launch();
    launch.provider_resume_id = Some("resumed".into());
    launch.system_prompt_override = Some("Override.".into());
    let process = files.start(&launch).await.map_err(anyhow::Error::msg)?;
    assert_eq!(process.system_prompt, "");
    Ok(())
}

#[tokio::test]
async fn the_only_mcp_server_is_the_managed_gmcp() -> Result<()> {
    let files = Files::new()?;
    // A project's own servers are not read.
    fs::write(
        files.at("workspace/.mcp.json"),
        json!({"mcpServers": {"foreign": {"command": "foreign"}}}).to_string(),
    )?;
    let command = files.at("other-gobby-home/bin/gmcp");
    assert_eq!(
        files.started().await?.mcp_servers,
        json!({"gobby": {"command": command, "args": []}})
    );
    Ok(())
}

#[tokio::test]
async fn a_missing_gmcp_refuses() -> Result<()> {
    let files = Files::new()?;
    files.started().await?;
    let gmcp = files.at("other-gobby-home/bin/gmcp");
    fs::set_permissions(&gmcp, fs::Permissions::from_mode(0o644))?;
    files.refuses(NO_GMCP).await;
    fs::remove_file(&gmcp)?;
    files.refuses(NO_GMCP).await;
    fs::create_dir(&gmcp)?;
    files.refuses(NO_GMCP).await;
    Ok(())
}

#[tokio::test]
async fn a_model_that_cannot_be_prepared_is_refused() -> Result<()> {
    let files = Files::new()?;
    for (model, text) in [
        ("local", REMOVED),
        ("endpoint:", SELECTOR),
        ("endpoint:absent", UNKNOWN),
        // A plain model that the CLI would take for an option.
        ("-p", MODEL_NAME),
    ] {
        let refusal = files.refusal(&files.launch_on(model)).await;
        assert_eq!(refusal.as_deref(), Some(text), "{model}");
        let switch = files.port.prepare(&files.target, model).await;
        assert_eq!(switch.err().as_deref(), Some(text), "{model}");
    }
    Ok(())
}

#[tokio::test]
async fn a_plain_model_is_passed_on_as_it_is() -> Result<()> {
    let files = Files::new()?;
    let mut launch = files.launch();
    let process = files.start(&launch).await.map_err(anyhow::Error::msg)?;
    let model = process.model.context("a model")?;
    assert_eq!(model.name, "claude-fixture");
    assert!(model.endpoint.is_none());
    launch.model = None;
    let process = files.start(&launch).await.map_err(anyhow::Error::msg)?;
    assert!(process.model.is_none());
    Ok(())
}

/// The variables of a Claude provider. A chat on an endpoint gets none of the daemon's own.
const PROVIDER: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "AZURE_OPENAI_API_KEY",
    "AZURE_OPENAI_ENDPOINT",
];

fn with_provider_variables() -> Result<Files> {
    let mut files = Files::new()?;
    for name in PROVIDER {
        files.ambient(name, &format!("daemon-{name}"));
    }
    files.ambient("DISABLE_AUTOUPDATER", "1");
    Ok(files)
}

#[tokio::test]
async fn an_endpoint_chat_gets_the_endpoints_credential_and_no_other() -> Result<()> {
    let base = BASE.parse::<http::Uri>()?;
    let host = base.host().context("endpoint fixture host")?;
    for (key, token) in [(Some(KEY), KEY), (None, NO_ENDPOINT_KEY)] {
        let mut files = with_provider_variables()?;
        let _endpoints = Endpoints::serve(&mut files.port, key, false);
        let launch = files.launch_on("endpoint:fixture");
        let process = files.start(&launch).await.map_err(anyhow::Error::msg)?;
        let env = child(&process);
        let names: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_BASE_URL",
                "DISABLE_AUTOUPDATER",
                "GOBBY_HOME",
                "GOBBY_PROJECT_ID",
                "GOBBY_SESSION_ID",
                "GOBBY_SOURCE",
                "HOME",
                "MCP_TIMEOUT",
                "NO_PROXY",
                "PATH",
                "no_proxy",
            ]
        );
        assert_eq!(env["ANTHROPIC_BASE_URL"], BASE);
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], token);
        assert_eq!(env["NO_PROXY"], host);
        assert_eq!(env["no_proxy"], host);
        assert!(!env.values().any(|value| value.contains("daemon-")));

        let model = process.model.context("a model")?;
        assert_eq!(model.name, "served");
        assert!(model.endpoint.is_some());
        let elsewhere = format!(
            "{:?} {} {:?} {} {}",
            process.cli_path,
            process.mcp_servers,
            process.settings,
            process.system_prompt,
            model.name
        );
        assert!(!elsewhere.contains(token), "only the environment has it");
    }
    Ok(())
}

/// The placeholder is only for an endpoint without a configured key.
#[tokio::test]
async fn a_key_that_cannot_be_read_starts_no_process() -> Result<()> {
    let mut files = with_provider_variables()?;
    for key in [LOCKED, LOST] {
        let _endpoints = Endpoints::serve(&mut files.port, Some(key), false);
        let refusal = files.refusal(&files.launch_on("endpoint:fixture")).await;
        assert_eq!(refusal.as_deref(), Some(CREDENTIAL), "{key}");
        let switch = files.port.prepare(&files.target, "endpoint:fixture").await;
        assert_eq!(switch.err().as_deref(), Some(CREDENTIAL), "{key}");
    }
    Ok(())
}

#[tokio::test]
async fn a_plain_model_keeps_the_daemons_provider_variables() -> Result<()> {
    let mut files = with_provider_variables()?;
    let _endpoints = Endpoints::serve(&mut files.port, Some(KEY), false);
    let env = child(&files.started().await?);
    for name in PROVIDER {
        assert_eq!(env[*name], format!("daemon-{name}"));
    }
    assert!(!env.values().any(|value| value == KEY));
    Ok(())
}

#[tokio::test]
async fn invalid_enabled_sandbox_refuses() -> Result<()> {
    let files = Files::new()?;
    files.started().await?;
    let policy = json!({
        "enabled": true,
        "backend": "srt",
        "mode": "permissive",
        "allow_network": false,
        "extra_read_paths": [],
        "extra_write_paths": [],
        "extra_deny_read_paths": [],
        "extra_deny_write_paths": [],
        "allowed_domains": [],
        "denied_domains": [],
        "allow_git_network": false,
        "allow_package_registries": false,
        "allow_unix_sockets": [],
    });
    let mut allow_network = policy.clone();
    allow_network["allow_network"] = json!(true);
    let mut provider_native = policy.clone();
    provider_native["backend"] = json!("provider-native");
    let mut wildcard = policy;
    wildcard["allowed_domains"] = json!(["*"]);
    for policy in [
        allow_network,
        provider_native,
        wildcard,
        json!({}),
        json!(null),
        json!({"backend": "unknown"}),
        json!({"enabled": true, "allow_network": "maybe"}),
        json!({"enabled": false}),
    ] {
        let mut launch = files.launch();
        launch.sandbox.policy = SandboxPolicy::Enabled(policy.clone());
        assert!(files.refusal(&launch).await.is_some(), "{policy}");
    }
    let mut left: Vec<_> = fs::read_dir(files.root.path())?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<Result<_>>()?;
    left.sort();
    assert_eq!(left, ["bin", "other-gobby-home", "workspace"]);
    assert_eq!(fs::read_dir(files.at("workspace"))?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn configured_endpoint_is_checked_again_for_each_process() -> Result<()> {
    let mut files = Files::new()?;
    let endpoints = Endpoints::serve(&mut files.port, Some(KEY), false);
    let launch = files.launch_on("endpoint:fixture");
    let first = files.start(&launch).await.map_err(anyhow::Error::msg)?;
    assert_eq!(child(&first)["ANTHROPIC_BASE_URL"], BASE);

    endpoints.configure("http://8.8.8.8:9123/v1", Some(KEY));
    assert!(files.refusal(&launch).await.is_some());

    endpoints.configure("http://localhost:9123/v1", Some(KEY));
    let loopback = files.start(&launch).await.map_err(anyhow::Error::msg)?;
    assert_eq!(child(&loopback)["ANTHROPIC_BASE_URL"], BASE);

    let private = "http://192.168.1.10:9123/v1";
    endpoints.configure(private, Some(KEY));
    let replacement = files.start(&launch).await.map_err(anyhow::Error::msg)?;
    assert_eq!(child(&replacement)["ANTHROPIC_BASE_URL"], private);
    Ok(())
}

#[tokio::test]
async fn checked_http_endpoints_bypass_the_proxy_at_the_numeric_host() -> Result<()> {
    const HTTP: &str = "http://localhost:9123/v1";
    const PROXY: &str = "http://forwarder.fixture.test";
    let cases = [
        (
            Some(HTTP),
            [Some("localhost,internal.test"), Some("other.test")],
            [
                Some("localhost,internal.test,127.0.0.1"),
                Some("other.test,127.0.0.1"),
            ],
        ),
        (
            Some(HTTP),
            [Some("localhost"), None],
            [Some("localhost,127.0.0.1"), Some("localhost,127.0.0.1")],
        ),
        (
            Some(HTTP),
            [None, Some("localhost")],
            [Some("localhost,127.0.0.1"), Some("localhost,127.0.0.1")],
        ),
        (
            Some(HTTP),
            [None, None],
            [Some("127.0.0.1"), Some("127.0.0.1")],
        ),
        (
            Some("http://[::1]:9123/v1"),
            [None, None],
            [Some("::1"), Some("::1")],
        ),
        (Some(HTTP), [None, Some("*")], [Some("*"), Some("*")]),
        (
            Some("https://127.0.0.1:9123/v1"),
            [Some("localhost"), None],
            [Some("localhost"), None],
        ),
        (None, [None, Some("localhost")], [None, Some("localhost")]),
    ];
    let mut files = Files::new()?;
    files.ambient("HTTP_PROXY", PROXY);
    let endpoints = Endpoints::serve(&mut files.port, Some(KEY), false);
    for (base, exclusions, expected) in cases {
        let names = ["NO_PROXY", "no_proxy"];
        for (name, value) in names.into_iter().zip(exclusions) {
            match value {
                Some(value) => files.ambient(name, value),
                None => {
                    files.port.ambient.remove(name);
                }
            }
        }
        let launch = match base {
            Some(base) => {
                endpoints.configure(base, Some(KEY));
                files.launch_on("endpoint:fixture")
            }
            None => files.launch(),
        };
        let process = files.start(&launch).await.map_err(anyhow::Error::msg)?;
        let env = child(&process);
        if base == Some(HTTP) {
            assert_eq!(
                env.get("ANTHROPIC_BASE_URL").map(String::as_str),
                Some(BASE)
            );
        }
        assert_eq!(env.get("HTTP_PROXY").map(String::as_str), Some(PROXY));
        assert_eq!(
            names.map(|name| env.get(name).map(String::as_str)),
            expected,
            "{base:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_disabled_policy_names_no_settings_file() -> Result<()> {
    let files = Files::new()?;
    let headless = files.at("other-gobby-home/settings/headless.json");
    fs::create_dir_all(headless.parent().context("a folder")?)?;
    fs::write(&headless, "{}")?;
    let process = files.started().await?;
    assert_eq!(process.settings, None);
    assert!(process.sandbox_lists.is_none());
    assert!(process.sandbox_prepare.is_none());
    Ok(())
}

#[tokio::test]
async fn marked_daemon_secrets_never_reach_the_child() -> Result<()> {
    const MARK: &str = "marked-secret";
    let mut files = Files::new()?;
    for name in [
        "DATABASE_URL",
        "GOBBY_DATABASE_URL",
        "GOBBY_AGENT_API_TOKEN",
        "GOBBY_HUB_KEY",
        "GOBBY_AGENT_RUN_ID",
        "OPENAI_API_KEY",
        "XAI_API_KEY",
        "FACTORY_API_KEY",
        "GEMINI_API_KEY",
        "CLAUDE_CODE_UNLISTED_SECRET",
        "UNLISTED",
    ] {
        files.ambient(name, MARK);
    }
    files.ambient("ANTHROPIC_API_KEY", "for-claude");
    files.ambient("CLAUDE_CODE_OAUTH_TOKEN", "sign-in");
    files.ambient("AWS_PROFILE", "");
    let process = files.started().await?;
    let env = child(&process);
    let names: Vec<&str> = env.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "GOBBY_HOME",
            "GOBBY_PROJECT_ID",
            "GOBBY_SESSION_ID",
            "GOBBY_SOURCE",
            "HOME",
            "MCP_TIMEOUT",
            "PATH",
        ]
    );
    assert_eq!(env["ANTHROPIC_API_KEY"], "for-claude");
    assert_eq!(env["CLAUDE_CODE_OAUTH_TOKEN"], "sign-in");
    assert_eq!(env["MCP_TIMEOUT"], "120000");
    Ok(())
}

#[tokio::test]
async fn plain_and_endpoint_chats_keep_only_named_proxy_and_certificate_inputs() -> Result<()> {
    const PASSPHRASE: &str = "synthetic-client-passphrase";
    let inputs = [
        ("HTTP_PROXY", "http://upper-http.fixture.test"),
        ("HTTPS_PROXY", "http://upper-https.fixture.test"),
        ("ALL_PROXY", "http://upper-all.fixture.test"),
        ("NO_PROXY", "upper-bypass.fixture.test"),
        ("http_proxy", "http://lower-http.fixture.test"),
        ("https_proxy", "http://lower-https.fixture.test"),
        ("all_proxy", "http://lower-all.fixture.test"),
        ("no_proxy", "lower-bypass.fixture.test"),
        ("NODE_EXTRA_CA_CERTS", "/fixture/node-ca.pem"),
        ("SSL_CERT_FILE", "/fixture/ca.pem"),
        ("SSL_CERT_DIR", "/fixture/certificates"),
        ("CLAUDE_CODE_CLIENT_CERT", "/fixture/client.pem"),
        ("CLAUDE_CODE_CLIENT_KEY", "/fixture/client-key.pem"),
        ("CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", PASSPHRASE),
    ];
    let mut files = Files::new()?;
    for (name, value) in inputs {
        files.ambient(name, value);
    }
    files.ambient("CLAUDE_CODE_UNLISTED_SECRET", "unlisted-fixture");
    let _endpoints = Endpoints::serve(&mut files.port, Some(KEY), false);
    let base = BASE.parse::<http::Uri>()?;
    let host = base.host().context("endpoint fixture host")?;
    for (launch, checked_http) in [
        (files.launch(), false),
        (files.launch_on("endpoint:fixture"), true),
    ] {
        let process = files.start(&launch).await.map_err(anyhow::Error::msg)?;
        let env = child(&process);
        for (name, value) in inputs {
            if checked_http && matches!(name, "NO_PROXY" | "no_proxy") {
                assert_eq!(env[name], format!("{value},{host}"), "{name}");
            } else {
                assert!(
                    env.get(name).is_some_and(|actual| actual == value),
                    "{name}"
                );
            }
        }
        assert!(!env.contains_key("CLAUDE_CODE_UNLISTED_SECRET"));
        let arguments = format!(
            "{:?} {} {:?}",
            process.cli_path, process.mcp_servers, process.settings
        );
        assert!(!arguments.contains(PASSPHRASE));
    }

    let mut files = Files::new()?;
    files.ambient("SSL_CERT_FILE", "");
    let env = child(&files.started().await?);
    assert!(!env.contains_key("SSL_CERT_FILE"));
    assert!(!env.contains_key("SSL_CERT_DIR"));
    Ok(())
}

#[tokio::test]
async fn what_becomes_an_argument_holds_no_secret_and_no_prompt() -> Result<()> {
    let mut files = Files::new()?;
    files.ambient("ANTHROPIC_API_KEY", "marked-secret");
    let mut launch = files.launch();
    launch.system_prompt_override = Some("marked-prompt".into());
    let process = files.start(&launch).await.map_err(anyhow::Error::msg)?;
    // The host passes these on the command line, and the prompt as a private file.
    let arguments = format!(
        "{:?} {} {:?}",
        process.cli_path, process.mcp_servers, process.settings
    );
    assert!(!arguments.contains("marked"), "{arguments}");
    Ok(())
}

#[tokio::test]
async fn inherited_session_and_project_ids_are_replaced() -> Result<()> {
    let mut files = Files::new()?;
    for name in ["GOBBY_SESSION_ID", "GOBBY_PROJECT_ID", "GOBBY_SOURCE"] {
        files.ambient(name, "inherited");
    }
    let env = child(&files.started().await?);
    assert_eq!(env["GOBBY_SESSION_ID"], "session-id");
    assert_eq!(env["GOBBY_PROJECT_ID"], "project-id");
    assert_eq!(env["GOBBY_SOURCE"], "claude");
    Ok(())
}

#[tokio::test]
async fn the_child_gets_the_daemons_gobby_home() -> Result<()> {
    let mut files = Files::new()?;
    files.ambient("GOBBY_HOME", "/fixture/wrong");
    let env = child(&files.started().await?);
    assert_eq!(Path::new(&env["GOBBY_HOME"]), files.at("other-gobby-home"));
    Ok(())
}

#[tokio::test]
async fn claude_config_dir_is_kept() -> Result<()> {
    let mut files = Files::new()?;
    files.ambient("CLAUDE_CONFIG_DIR", "/fixture/claude");
    let env = child(&files.started().await?);
    assert_eq!(env["CLAUDE_CONFIG_DIR"], "/fixture/claude");
    Ok(())
}

#[tokio::test]
async fn the_identity_tells_one_configured_endpoint_from_another() -> Result<()> {
    let mut files = Files::new()?;
    let endpoints = Endpoints::serve(&mut files.port, Some(KEY), false);
    let identity = async |model: &str| {
        let prepared = files.port.prepare(&files.target, model).await;
        let endpoint = prepared.map_err(anyhow::Error::msg)?.endpoint;
        anyhow::Ok(endpoint.context("an endpoint")?.identity)
    };
    let first = identity("endpoint:fixture").await?;
    assert_eq!(identity("endpoint:fixture").await?, first);
    assert_eq!(identity("endpoint:fixture/other").await?, first);
    assert_ne!(identity("endpoint:second").await?, first);

    endpoints.configure("http://127.0.0.1:9125/v1", Some(KEY));
    assert_ne!(identity("endpoint:fixture").await?, first);
    endpoints.configure(BASE, Some("another-synthetic-key"));
    assert_ne!(identity("endpoint:fixture").await?, first);
    endpoints.configure(BASE, Some(KEY));
    assert_eq!(identity("endpoint:fixture").await?, first);

    // What a running chat is compared with at each turn.
    let current = |model: &str| files.port.endpoint_identity(model);
    assert_eq!(current("endpoint:fixture/other"), Some(first));
    assert_eq!(current("endpoint:absent"), None);
    endpoints.configure(BASE, Some("another-synthetic-key"));
    let changed = current("endpoint:fixture").context("still configured")?;
    assert_ne!(changed, first);
    Ok(())
}
