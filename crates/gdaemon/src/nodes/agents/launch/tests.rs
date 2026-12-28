use super::{
    ExitReason, LaunchContext, LaunchFailure, NodeAgents, RunPhase, SpawnPayload, SrtInstallation,
    exec_with_private_stdin, policy_inputs, prepare, prepare_plan, sandbox_from_inputs,
    settle_exit, write_private, write_prompt_file,
};
use crate::node_commands::PromptTransport;
use crate::nodes::agents::agy_gate::AGY_REQUIRED_VERSION;
use crate::nodes::agents::repair::{RepairEnv, mcp_config};
use crate::nodes::agents::state::RunRecord;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};

fn installation() -> SrtInstallation {
    SrtInstallation {
        root: PathBuf::new(),
        node: PathBuf::new(),
        runner: PathBuf::new(),
    }
}

struct DroidPlanFixture {
    _temp: tempfile::TempDir,
    gobby_home: PathBuf,
    workspace: PathBuf,
    executable: PathBuf,
    context: LaunchContext,
    payload: SpawnPayload,
}

impl DroidPlanFixture {
    fn new(resume: Option<&str>) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let gobby_home = root.join("gobby");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let build = root.join("build");
        let bin = root.join("bin");
        for path in [&gobby_home, &home, &workspace, &build, &bin] {
            fs::create_dir(path)?;
        }
        let executable = bin.join("droid");
        let preflight = bin.join("preflight");
        for (path, status) in [(&executable, 99), (&preflight, 0)] {
            fs::write(path, format!("#!/bin/sh\nexit {status}\n"))?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }

        let corpus: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/node_launch/corpus.json"
        )))?;
        let payload = corpus["cases"]
            .as_array()
            .context("launch cases")?
            .iter()
            .find(|case| case["name"] == "droid-exec")
            .context("Droid exec case")?;
        let mut payload: SpawnPayload =
            serde_json::from_value(payload["inputs"]["payload"].clone())?;
        payload.resume_session_id = resume.map(str::to_owned);
        payload.prompt_transport = Some(PromptTransport::PrivateV1);
        payload.source_root = workspace.to_str().context("workspace path")?.into();
        payload.build_root = build.to_str().context("build path")?.into();
        payload.extra_env.clear();
        payload.prompt.clear();

        let path_env = bin.to_str().context("fixture binary path")?.to_owned();
        let context = LaunchContext {
            installation: SrtInstallation {
                root: bin,
                node: preflight.clone(),
                runner: preflight,
            },
            front_door_url: "http://127.0.0.1:17890".into(),
            home: home.clone(),
            ambient: BTreeMap::from([
                ("HOME".into(), home.to_str().context("home path")?.into()),
                ("PATH".into(), path_env.clone()),
            ]),
            path_env,
            cache_env: BTreeMap::new(),
            daemon_port: 17890,
            websocket_port: 17891,
            platform: "linux".into(),
        };
        Ok(Self {
            _temp: temp,
            gobby_home,
            workspace,
            executable,
            context,
            payload,
        })
    }

    fn settings_path(&self) -> PathBuf {
        self.gobby_home
            .join("run/sandbox")
            .join(&self.payload.run_id)
            .join("assets/droid-settings.json")
    }

    fn prepare(&self) -> Result<Vec<String>, LaunchFailure> {
        prepare_plan(
            &self.gobby_home,
            &self.context,
            &self.payload.run_id,
            &self.payload,
            &self.workspace,
        )
        .map(|(argv, _, _)| argv)
    }

    fn provider_args<'a>(&self, argv: &'a [String]) -> Result<&'a [String]> {
        let provider_index = argv
            .iter()
            .position(|arg| Path::new(arg) == self.executable)
            .context("prepared plan includes the fake Droid executable")?;
        Ok(&argv[provider_index + 1..])
    }

    fn expected_exec_args(&self) -> Result<Vec<&str>> {
        let mut expected = vec!["exec"];
        if let Some(resume) = self.payload.resume_session_id.as_deref() {
            expected.extend(["--session-id", resume]);
        }
        expected.extend([
            "--cwd",
            self.workspace.to_str().context("workspace path")?,
            "--model",
            "model-x",
            "--reasoning-effort",
            "high",
            "--auto",
            "high",
        ]);
        Ok(expected)
    }
}

#[test]
fn droid_exec_plan_passes_one_private_settings_path_for_fresh_and_resume() -> Result<()> {
    for resume in [None, Some("fixture-resume")] {
        let fixture = DroidPlanFixture::new(resume)?;
        let argv = fixture
            .prepare()
            .map_err(|error| anyhow::anyhow!("{}", error.detail))?;
        let settings = fixture.settings_path();
        let mut expected = fixture.expected_exec_args()?;
        expected.extend(["--settings", settings.to_str().context("settings path")?]);
        assert_eq!(fixture.provider_args(&argv)?, expected.as_slice());
        assert!(settings.is_absolute());
        let metadata = fs::symlink_metadata(&settings)?;
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(settings.parent().context("settings directory")?)?
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(settings)?)?,
            json!({"hooks": {"hooksDisabled": false}})
        );
    }
    Ok(())
}

#[test]
fn droid_unmarked_exec_preserves_legacy_args_and_creates_no_settings() -> Result<()> {
    let mut fixture = DroidPlanFixture::new(None)?;
    fixture.payload.prompt_transport = None;
    let prompt = "legacy synthetic first line\nsecond line";
    fixture.payload.prompt = prompt.into();
    let (argv, _, _) = prepare(
        &fixture.gobby_home,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.workspace,
    )
    .map_err(|error| anyhow::anyhow!("{}", error.detail))?;

    let mut expected = fixture.expected_exec_args()?;
    expected.push(prompt);
    assert_eq!(fixture.provider_args(&argv)?, expected.as_slice());
    assert!(!fixture.settings_path().exists());
    Ok(())
}

const FOREIGN_SESSION: &str = "different-daemon-session-fixture";
const FOREIGN_ENV: [(&str, &str); 8] = [
    ("GOBBY_SESSION_ID", FOREIGN_SESSION),
    ("GOBBY_PARENT_SESSION_ID", "different-daemon-parent-fixture"),
    ("GOBBY_AGENT_RUN_ID", "foreign-run-fixture"),
    ("GOBBY_PROJECT_ID", "foreign-project-fixture"),
    ("GOBBY_DAEMON_URL", "http://127.0.0.1:17990"),
    ("GOBBY_TERMINAL_ID", "foreign-terminal-fixture"),
    ("GOBBY_AGENT_API_TOKEN", "foreign-token-fixture"),
    ("SYNTHETIC_DAEMON_ONLY", "foreign-marker-fixture"),
];

fn fixture_with_ambient_env() -> Result<DroidPlanFixture> {
    let mut fixture = DroidPlanFixture::new(None)?;
    let scratch = fixture.gobby_home.parent().context("fixture root")?;
    fixture.context.ambient.extend([
        (
            "TMPDIR".into(),
            scratch.to_str().context("fixture root")?.into(),
        ),
        ("TERM".into(), "xterm-256color".into()),
    ]);
    fixture.context.ambient.extend(
        FOREIGN_ENV
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    fixture.payload.prompt_transport = None;
    Ok(fixture)
}

fn prepared_sandbox_env(fixture: &DroidPlanFixture) -> Result<BTreeMap<String, String>> {
    prepare(
        &fixture.gobby_home,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.workspace,
    )
    .map(|(_, env, _)| env)
    .map_err(|error| anyhow::anyhow!("{}", error.detail))
}

#[test]
fn sandboxed_spawn_keeps_the_payload_identity() -> Result<()> {
    let mut fixture = fixture_with_ambient_env()?;
    let parent = "payload-parent-fixture";
    fixture.payload.parent_session_id = Some(parent.into());
    let env = prepared_sandbox_env(&fixture)?;
    for (key, expected) in [
        ("GOBBY_SESSION_ID", fixture.payload.session_id.as_str()),
        ("GOBBY_AGENT_RUN_ID", fixture.payload.run_id.as_str()),
        ("GOBBY_PROJECT_ID", fixture.payload.project_id.as_str()),
        ("GOBBY_PARENT_SESSION_ID", parent),
        ("GOBBY_DAEMON_URL", fixture.context.front_door_url.as_str()),
    ] {
        assert_eq!(env.get(key).map(String::as_str), Some(expected), "{key}");
    }
    assert!(env.values().all(|value| !value.contains(FOREIGN_SESSION)));
    let cache = fixture
        .gobby_home
        .join("run/sandbox")
        .join(&fixture.payload.run_id)
        .join("cache/uv-cache-dir");
    assert_eq!(
        env.get("UV_CACHE_DIR").map(Path::new),
        Some(cache.as_path())
    );
    Ok(())
}

#[test]
fn sandboxed_spawn_drops_daemon_only_env_and_preserves_allowed_values() -> Result<()> {
    let mut fixture = fixture_with_ambient_env()?;
    fixture.payload.parent_session_id = None;
    fixture
        .context
        .ambient
        .insert("OCR_NO_UPDATE".into(), "1".into());
    let env = prepared_sandbox_env(&fixture)?;
    for key in [
        "SYNTHETIC_DAEMON_ONLY",
        "GOBBY_TERMINAL_ID",
        "GOBBY_AGENT_API_TOKEN",
        "GOBBY_PARENT_SESSION_ID",
    ] {
        assert!(!env.contains_key(key), "{key} must be absent");
    }
    assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"));
    assert_eq!(env.get("OCR_NO_UPDATE").map(String::as_str), Some("1"));
    let run_root = fixture
        .gobby_home
        .join("run/sandbox")
        .join(&fixture.payload.run_id);
    let run_tmp = PathBuf::from(fs::read_to_string(run_root.join("tmp-path"))?);
    for (key, expected) in [
        ("TMPDIR", &run_tmp),
        ("UV_CACHE_DIR", &run_root.join("cache/uv-cache-dir")),
        ("GOBBY_SRT_TMPDIR", &run_tmp),
    ] {
        assert_eq!(
            env.get(key).map(Path::new),
            Some(expected.as_path()),
            "{key}"
        );
    }
    fixture
        .context
        .ambient
        .retain(|key, _| matches!(key.as_str(), "HOME" | "PATH" | "TERM" | "TMPDIR"));
    let clean_env = prepared_sandbox_env(&fixture)?;
    let changed_names: std::collections::BTreeSet<_> = env
        .keys()
        .chain(clean_env.keys())
        .filter(|key| env.get(*key) != clean_env.get(*key))
        .collect();
    assert!(
        changed_names.is_empty(),
        "environment differs: {changed_names:?}"
    );
    Ok(())
}

#[test]
fn sandbox_preflight_gets_the_filtered_environment() -> Result<()> {
    let fixture = fixture_with_ambient_env()?;
    assert!(
        ["CARGO_MANIFEST_DIR", "NEXTEST", "GOBBY_TEST_PROTECT"]
            .into_iter()
            .any(|name| std::env::var_os(name).is_some()),
        "the test runner must supply an inherited-environment witness"
    );
    fs::write(
        &fixture.context.installation.node,
        concat!(
            "#!/bin/sh\n",
            "failures=''\n",
            "[ -z \"${SYNTHETIC_DAEMON_ONLY+x}\" ] || ",
            "failures=\"$failures unfiltered-launch-map\"\n",
            "[ -z \"${CARGO_MANIFEST_DIR+x}${NEXTEST+x}${GOBBY_TEST_PROTECT+x}\" ] || ",
            "failures=\"$failures inherited-process-environment\"\n",
            "[ \"${TERM-}\" = xterm-256color ] || ",
            "failures=\"$failures missing-allowlisted-value\"\n",
            "[ -z \"$failures\" ] || { printf '%s\\n' \"$failures\" >&2; exit 1; }\n",
        ),
    )?;
    prepared_sandbox_env(&fixture)?;
    Ok(())
}

#[test]
fn sandbox_preflight_refusal_removes_the_original_prompt() -> Result<()> {
    let mut fixture = fixture_with_ambient_env()?;
    fixture.payload.prompt = "synthetic preparation prompt".into();
    let prompt_file = fixture
        .gobby_home
        .join(format!("node/prompts/{}.md", fixture.payload.run_id));
    let stat_args = if cfg!(target_os = "macos") {
        "-f '%Lp'"
    } else {
        "-c '%a'"
    };
    let prompt_arg = crate::nodes::agents::repair::shell_quote(
        prompt_file.to_str().context("original prompt path")?,
    );
    fs::write(
        &fixture.context.installation.node,
        format!(
            "#!/bin/sh\nmode=$(/usr/bin/stat {stat_args} {prompt_arg})\n\
             if [ \"$mode\" = 600 ]; then echo fixture-refused >&2; fi\nexit 1\n",
        ),
    )?;

    let error = prepared_sandbox_env(&fixture).expect_err("preflight must refuse preparation");

    assert!(!prompt_file.try_exists()?, "remove the refused prompt");
    assert!(
        error.to_string().contains("fixture-refused"),
        "preflight must see the original prompt with mode 0600"
    );
    Ok(())
}

#[test]
fn sandbox_protects_daemon_hook_config_without_exporting_its_location() -> Result<()> {
    let mut fixture = fixture_with_ambient_env()?;
    let hooks = fixture.workspace.join("operator-hooks");
    fs::create_dir(&hooks)?;
    let protected = hooks.join("hooks.json");
    fs::write(&protected, "{}")?;
    fixture.context.ambient.insert(
        "GOBBY_HOOKS_DIR".into(),
        hooks.to_str().context("fixture hooks directory")?.into(),
    );
    let env = prepared_sandbox_env(&fixture)?;
    let settings = fixture.settings_path().with_file_name("settings.json");
    let policy: Value = serde_json::from_slice(&fs::read(settings)?)?;
    let denied = policy["filesystem"]["denyWrite"]
        .as_array()
        .context("SRT write deny list")?;
    assert!(
        denied
            .iter()
            .any(|entry| entry.as_str().map(Path::new) == Some(protected.as_path()))
    );
    assert!(!env.contains_key("GOBBY_HOOKS_DIR"));
    Ok(())
}

fn provider_fixture_with_ambient_env(provider: &str) -> Result<DroidPlanFixture> {
    let mut fixture = fixture_with_ambient_env()?;
    fixture.payload.provider = provider.into();
    fs::copy(
        &fixture.executable,
        fixture.executable.with_file_name(provider),
    )?;
    let claude_json = fixture.context.home.join(".claude.json");
    tokio::runtime::Builder::new_current_thread()
        .build()?
        .block_on(mcp_config(
            &fixture.workspace,
            provider,
            &RepairEnv {
                home: &fixture.gobby_home,
                hooks_dir: &fixture.gobby_home,
                claude_json: &claude_json,
                uv: None,
                seed_timeout: std::time::Duration::from_secs(1),
            },
        ))?;
    Ok(fixture)
}

#[test]
fn marked_empty_oneshot_uses_no_private_stdin_wrapper() -> Result<()> {
    let mut fixture = provider_fixture_with_ambient_env("agy")?;
    let agy = fixture.executable.with_file_name("agy");
    fs::write(
        &agy,
        format!(
            "#!/bin/sh\n\
             [ \"$#\" -eq 1 ] && [ \"$1\" = --version ] || exit 99\n\
             printf '%s\\n' '{AGY_REQUIRED_VERSION}'\n"
        ),
    )?;
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700))?;
    fixture.payload.prompt_transport = Some(PromptTransport::PrivateV1);
    fixture.payload.execution_mode = Some("one_shot".into());
    let run_id = &fixture.payload.run_id;
    assert!(fixture.payload.prompt.is_empty());

    let (argv, _, _) = prepare(
        &fixture.gobby_home,
        &fixture.context,
        run_id,
        &fixture.payload,
        &fixture.workspace,
    )
    .map_err(|failure| anyhow::anyhow!("{}", failure.detail))?;

    assert!(
        !argv.iter().any(|arg| arg == super::private_stdin::COMMAND),
        "no private stdin wrapper for an empty prompt"
    );
    let stdin =
        super::private_stdin_path(&fixture.gobby_home, run_id).context("fixture stdin path")?;
    assert!(
        !stdin.try_exists()?,
        "no private stdin file for an empty prompt"
    );
    Ok(())
}

#[test]
fn sandboxed_codex_protects_default_and_ambient_config_homes() -> Result<()> {
    let mut fixture = provider_fixture_with_ambient_env("codex")?;
    let alternate = fixture.workspace.join("alternate-codex");
    fixture.context.ambient.insert(
        "CODEX_HOME".into(),
        alternate.to_str().context("alternate config home")?.into(),
    );
    let controls = [
        fixture.context.home.join(".codex/config.toml"),
        alternate.join("config.toml"),
    ];
    for path in &controls {
        fs::create_dir_all(path.parent().context("config directory")?)?;
        fs::write(path, "")?;
        fixture
            .payload
            .sandbox
            .extra_write_paths
            .push(path.to_str().context("config path")?.into());
    }
    let env = prepared_sandbox_env(&fixture)?;
    let settings = fixture.settings_path().with_file_name("settings.json");
    let policy: Value = serde_json::from_slice(&fs::read(settings)?)?;
    let denied = policy["filesystem"]["denyWrite"]
        .as_array()
        .context("SRT write deny list")?;
    for (label, path) in ["default config", "alternate config"]
        .into_iter()
        .zip(&controls)
    {
        assert!(
            denied
                .iter()
                .any(|entry| entry.as_str().map(Path::new) == Some(path.as_path())),
            "{label} must be write-denied"
        );
    }
    assert!(!env.contains_key("CODEX_HOME"));
    Ok(())
}

#[test]
fn sandboxed_codex_preserves_explicit_config_home() -> Result<()> {
    let (env, explicit) = explicit_config_home_fixture("codex", "CODEX_HOME", &["config.toml"])?;
    assert_eq!(
        env.get("CODEX_HOME").map(String::as_str),
        Some(explicit.as_str())
    );
    Ok(())
}

#[test]
fn sandboxed_claude_preserves_explicit_config_home() -> Result<()> {
    let (env, explicit) = explicit_config_home_fixture(
        "claude",
        "CLAUDE_CONFIG_DIR",
        &["settings.json", ".claude.json"],
    )?;
    assert_eq!(
        env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(explicit.as_str())
    );
    Ok(())
}

#[test]
fn sandboxed_codex_denies_missing_config_through_a_symlink() -> Result<()> {
    let mut fixture = provider_fixture_with_ambient_env("codex")?;
    let target = fixture.workspace.join("config-target");
    let link = fixture.workspace.join("config-link");
    fs::create_dir(&target)?;
    std::os::unix::fs::symlink(&target, &link)?;
    fixture.payload.extra_env.insert(
        "CODEX_HOME".into(),
        link.to_str().context("linked config home")?.into(),
    );
    fixture
        .payload
        .sandbox
        .extra_write_paths
        .push(fixture.workspace.to_str().context("workspace path")?.into());
    prepared_sandbox_env(&fixture)?;
    let settings = fixture.settings_path().with_file_name("settings.json");
    let policy: Value = serde_json::from_slice(&fs::read(settings)?)?;
    let denied = policy["filesystem"]["denyWrite"]
        .as_array()
        .context("SRT write deny list")?;
    for directory in [&link, &target] {
        let config = directory.join("config.toml");
        assert!(
            !config.exists(),
            "the launch must leave the fixture config absent"
        );
        assert!(
            denied
                .iter()
                .any(|entry| entry.as_str().map(Path::new) == Some(config.as_path())),
            "the config deny must cover both the symlink and its target"
        );
    }
    Ok(())
}

#[test]
fn sandboxed_codex_refuses_an_ambiguous_explicit_config_home() -> Result<()> {
    for value in [
        "relative-config",
        "~/relative-config",
        "",
        "/link/../ambiguous",
    ] {
        let mut fixture = provider_fixture_with_ambient_env("codex")?;
        fixture
            .payload
            .extra_env
            .insert("CODEX_HOME".into(), value.into());
        let failure = prepared_sandbox_env(&fixture).expect_err("config home must be absolute");
        assert!(
            failure
                .to_string()
                .contains("explicit CODEX_HOME must name an absolute path"),
            "{value:?}: {failure}"
        );
    }
    Ok(())
}

#[test]
fn sandboxed_codex_warns_by_name_when_ambient_config_home_is_dropped() -> Result<()> {
    let mut fixture = provider_fixture_with_ambient_env("codex")?;
    let marker = "synthetic-ambient-codex-home-value";
    let configured = fixture.workspace.join(marker);
    fixture.context.ambient.insert(
        "CODEX_HOME".into(),
        configured.to_str().context("ambient config home")?.into(),
    );
    let log = fixture.gobby_home.join("fixture.log");
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(fs::File::create_new(&log)?))
        .finish();
    tracing::subscriber::with_default(subscriber, || prepared_sandbox_env(&fixture))?;
    let trace = fs::read_to_string(log)?;
    assert_eq!(
        trace
            .lines()
            .filter(|line| line.contains("Ambient CODEX_HOME"))
            .count(),
        1
    );
    assert!(!trace.contains(marker));
    Ok(())
}

fn explicit_config_home_fixture(
    provider: &str,
    name: &str,
    filenames: &[&str],
) -> Result<(BTreeMap<String, String>, String)> {
    let mut fixture = provider_fixture_with_ambient_env(provider)?;
    let ambient = fixture.workspace.join("ambient-config");
    let explicit = fixture.workspace.join("requested-config");
    fixture.context.ambient.insert(
        name.into(),
        ambient.to_str().context("ambient config home")?.into(),
    );
    let expected: String = explicit.to_str().context("requested config home")?.into();
    fixture
        .payload
        .extra_env
        .insert(name.into(), expected.clone());
    for root in [&ambient, &explicit] {
        fs::create_dir(root)?;
        for file in filenames {
            let path = root.join(file);
            fs::write(&path, "{}")?;
            fixture
                .payload
                .sandbox
                .extra_write_paths
                .push(path.to_str().context("config path")?.into());
        }
    }
    let env = prepared_sandbox_env(&fixture)?;
    let settings = fixture.settings_path().with_file_name("settings.json");
    let policy: Value = serde_json::from_slice(&fs::read(settings)?)?;
    let denied = policy["filesystem"]["denyWrite"]
        .as_array()
        .context("SRT write deny list")?;
    for (label, root) in [("ambient", &ambient), ("explicit", &explicit)] {
        for file in filenames {
            let path = root.join(file);
            assert!(
                denied
                    .iter()
                    .any(|entry| entry.as_str().map(Path::new) == Some(path.as_path())),
                "{provider}: {label} config file {file} must be write-denied"
            );
        }
    }
    Ok((env, expected))
}

#[test]
fn managed_sandboxed_spawn_keeps_only_launch_environment() -> Result<()> {
    let mut fixture = fixture_with_ambient_env()?;
    fixture.payload.parent_session_id = None;
    let execution = fixture
        .gobby_home
        .join("runtime/managed-executions/fixture");
    fs::create_dir_all(&execution)?;
    let bootstrap = execution.join("bootstrap.json");
    let bootstrap = bootstrap.to_str().context("fixture bootstrap path")?;
    fixture
        .context
        .cache_env
        .insert("GOBBY_MANAGED_EXECUTION_BOOTSTRAP".into(), bootstrap.into());
    fixture.payload.extra_env.insert(
        "GOBBY_MANAGED_EXECUTION_BOOTSTRAP".into(),
        "foreign-bootstrap-fixture".into(),
    );
    let env = prepared_sandbox_env(&fixture)?;
    for (key, expected) in [
        ("GOBBY_SESSION_ID", fixture.payload.session_id.as_str()),
        ("GOBBY_AGENT_RUN_ID", fixture.payload.run_id.as_str()),
        ("GOBBY_PROJECT_ID", fixture.payload.project_id.as_str()),
        ("GOBBY_DAEMON_URL", fixture.context.front_door_url.as_str()),
    ] {
        assert_eq!(env.get(key).map(String::as_str), Some(expected), "{key}");
    }
    for key in [
        "SYNTHETIC_DAEMON_ONLY",
        "GOBBY_PARENT_SESSION_ID",
        "GOBBY_TERMINAL_ID",
        "GOBBY_AGENT_API_TOKEN",
    ] {
        assert!(!env.contains_key(key), "{key} must be absent");
    }
    assert_eq!(
        env.get("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
            .map(String::as_str),
        Some(bootstrap)
    );
    assert_eq!(
        env.get("ZDOTDIR").map(Path::new),
        Some(execution.join("assets").as_path())
    );
    Ok(())
}

#[test]
fn sandboxed_spawn_never_exports_planted_ambient_values() -> Result<()> {
    let fixture = fixture_with_ambient_env()?;
    let env = prepared_sandbox_env(&fixture)?;
    let contaminated_keys: Vec<_> = env
        .iter()
        .filter(|(_, value)| {
            FOREIGN_ENV
                .iter()
                .any(|(_, foreign)| value.contains(*foreign))
        })
        .map(|(key, _)| key)
        .collect();
    assert!(
        contaminated_keys.is_empty(),
        "foreign values in: {contaminated_keys:?}"
    );
    Ok(())
}

#[test]
fn sandboxed_spawn_exports_home_and_path() -> Result<()> {
    let fixture = fixture_with_ambient_env()?;
    let env = prepared_sandbox_env(&fixture)?;
    assert_eq!(
        env.get("HOME").map(Path::new),
        Some(fixture.context.home.as_path())
    );
    let path = env.get("PATH").context("launch PATH")?;
    assert!(std::env::split_paths(path).any(|part| part == Path::new(&fixture.context.path_env)));
    Ok(())
}

#[test]
fn sandboxed_spawn_refuses_missing_path() -> Result<()> {
    let mut fixture = fixture_with_ambient_env()?;
    fixture.context.ambient.remove("PATH");
    let failure = prepare(
        &fixture.gobby_home,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.workspace,
    )
    .err()
    .context("sandboxed spawn must refuse missing PATH")?;
    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert_eq!(failure.detail, "sandboxed spawn requires PATH");
    Ok(())
}

#[test]
fn sandboxed_spawn_refuses_empty_payload_session_even_with_ambient_session() -> Result<()> {
    let mut fixture = fixture_with_ambient_env()?;
    fixture.payload.session_id.clear();
    let failure = prepare(
        &fixture.gobby_home,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.workspace,
    )
    .map(|_| ())
    .expect_err("empty payload session must refuse before spawning");

    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert_eq!(
        failure.detail,
        "sandboxed spawn has no GOBBY_SESSION_ID; refusing a shared cache directory"
    );
    Ok(())
}

#[test]
fn droid_exec_plan_refuses_a_preexisting_settings_link() -> Result<()> {
    let fixture = DroidPlanFixture::new(None)?;
    let settings = fixture.settings_path();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(settings.parent().context("settings directory")?)?;
    let target = fixture.gobby_home.join("sentinel");
    fs::write(&target, b"preserve this file")?;
    symlink(&target, &settings)?;
    fs::write(
        &fixture.executable,
        "#!/bin/sh\n: > provider-started\nexit 99\n",
    )?;

    let failure = fixture
        .prepare()
        .expect_err("an existing link must refuse preparation");
    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert_eq!(failure.detail, "droid_settings_file_unavailable");
    assert_eq!(fs::read_link(&settings)?, target);
    assert_eq!(fs::read(&target)?, b"preserve this file");
    assert!(!fixture.workspace.join("provider-started").try_exists()?);
    Ok(())
}

#[test]
fn droid_exec_plan_refuses_a_replaced_settings_parent() -> Result<()> {
    let fixture = DroidPlanFixture::new(None)?;
    let settings = fixture.settings_path();
    let assets = settings.parent().context("settings directory")?;
    let target = fixture.gobby_home.join("settings-sentinel");
    fs::DirBuilder::new().mode(0o700).create(&target)?;
    let target_arg = crate::nodes::agents::repair::shell_quote(
        target.to_str().context("settings sentinel path")?,
    );
    // Replace the directory only after the sandbox has staged its own files.
    fs::write(
        &fixture.context.installation.node,
        format!(
            "#!/bin/sh\nset -eu\n[ \"$2\" = --settings ]\nassets=${{3%/*}}\n\
             /bin/mv \"$assets\" \"$assets-original\"\n/bin/ln -s {target_arg} \"$assets\"\n",
        ),
    )?;
    fs::write(
        &fixture.executable,
        "#!/bin/sh\n: > provider-started\nexit 99\n",
    )?;

    let failure = fixture
        .prepare()
        .expect_err("a replaced settings parent must refuse preparation");
    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert_eq!(failure.detail, "droid_settings_file_unavailable");
    assert_eq!(fs::read_link(assets)?, target);
    assert!(fs::read_dir(&target)?.next().is_none());
    assert!(!fixture.workspace.join("provider-started").try_exists()?);
    Ok(())
}

#[tokio::test]
async fn droid_settings_retire_on_the_exact_host_exit() -> Result<()> {
    let home = tempfile::tempdir()?;
    let agents = NodeAgents::open(home.path())?;
    let run_id = "run-fixture";
    let assets = home.path().join("run/sandbox").join(run_id).join("assets");
    let settings = assets.join("droid-settings.json");
    write_private(&assets, &settings, "{}")?;
    {
        let mut state = agents.state.lock().await;
        state.runs.insert(
            run_id.into(),
            RunRecord {
                terminal_id: "terminal-fixture".into(),
                phase: RunPhase::Launched,
                accepted_at_ms: 1,
                workspace: None,
                host_terminal_id: Some("host-fixture".into()),
                prompt_exit_pending: false,
            },
        );
        state.commit(&agents.home, &agents.changed)?;
    }

    settle_exit(&agents, "different-host-fixture", Some(0)).await?;
    assert!(settings.is_file());
    settle_exit(&agents, "host-fixture", Some(0)).await?;
    assert!(!settings.exists());
    Ok(())
}

#[test]
fn sandbox_composition_failure_removes_the_original_prompt() -> Result<()> {
    let fixture = fixture_with_ambient_env()?;
    let run_id = &fixture.payload.run_id;
    let prompt = write_prompt_file(&fixture.gobby_home, run_id, "synthetic preparation prompt")
        .map_err(|failure| anyhow::anyhow!("{}", failure.detail))?;
    let inputs = policy_inputs(
        &fixture.gobby_home,
        &fixture.context,
        run_id,
        &fixture.payload,
        &fixture.workspace,
        &prompt,
    );

    let failure = sandbox_from_inputs(inputs, &prompt, &fixture.context.installation, |_| {
        assert!(
            prompt.is_file(),
            "composition must receive the original prompt"
        );
        Err::<(), _>(LaunchFailure::new(
            ExitReason::PrepareFailed,
            "synthetic composition failure",
        ))
    })
    .expect_err("composition failure must refuse preparation");

    assert_eq!(failure.detail, "synthetic composition failure");
    assert!(
        !prompt.try_exists()?,
        "remove the failed preparation's prompt"
    );
    Ok(())
}

#[test]
fn the_prompt_file_is_removed_when_the_operator_lookup_fails() {
    let dir = tempfile::tempdir().expect("temp dir");
    let prompt_file = dir.path().join("run.md");
    fs::write(&prompt_file, "prompt").expect("write prompt file");

    let failure = sandbox_from_inputs(
        Err(anyhow::anyhow!("passwd lookup failed")),
        &prompt_file,
        &installation(),
        Ok,
    )
    .expect_err("an unresolved operator account fails the launch");

    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert!(
        !prompt_file.exists(),
        "the prompt file must not outlive a failed preparation"
    );
}

#[test]
fn a_failed_removal_is_reported_beside_the_preparation_failure() {
    let dir = tempfile::tempdir().expect("temp dir");
    // A directory at the prompt path makes the removal fail, which is not a missing file.
    let prompt_file = dir.path().join("run.md");
    fs::create_dir(&prompt_file).expect("create blocking directory");

    let failure = sandbox_from_inputs(
        Err(anyhow::anyhow!("passwd lookup failed")),
        &prompt_file,
        &installation(),
        Ok,
    )
    .expect_err("an unresolved operator account fails the launch");

    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert!(
        failure.detail.contains("passwd lookup failed"),
        "{}",
        failure.detail
    );
    assert!(
        failure.detail.contains("remove prompt file"),
        "{}",
        failure.detail
    );
}

const STDIN_FIXTURE: &str = "synthetic first line\nsynthetic second line";

#[test]
fn private_stdin_reaches_the_child_after_the_file_is_unlinked() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let input = home.path().join("input");
    write_private(home.path(), &input, STDIN_FIXTURE)?;
    let child = private_stdin_wrapper(home.path())?;

    assert!(
        child.status.success(),
        "the private stdin wrapper must exec"
    );
    assert!(!input.try_exists()?);
    assert!(std::fs::read(home.path().join("received"))? == STDIN_FIXTURE.as_bytes());
    Ok(())
}

#[test]
fn private_stdin_open_failure_does_not_start_the_child() -> anyhow::Result<()> {
    if let Some(home) = std::env::var_os("GOBBY_PRIVATE_STDIN_TEST_HOME") {
        private_stdin_wrapper_child(Path::new(&home));
    }
    let home = tempfile::tempdir()?;
    let child = private_stdin_wrapper(home.path())?;

    assert!(!child.status.success());
    assert!(!home.path().join("started").try_exists()?);
    assert_eq!(child.stderr, b"prompt_stdin_open_failed\n");
    Ok(())
}

fn private_stdin_wrapper(home: &Path) -> std::io::Result<std::process::Output> {
    std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "nodes::agents::launch::tests::private_stdin_open_failure_does_not_start_the_child",
            "--nocapture",
        ])
        .env("GOBBY_PRIVATE_STDIN_TEST_HOME", home)
        .output()
}

fn private_stdin_wrapper_child(home: &Path) -> ! {
    let input = home.join("input");
    let mut child = std::process::Command::new("/bin/sh");
    child
        .args([
            "-c",
            ": > started; test ! -e \"$1\" || exit 7; exec /bin/cat > received",
            "fixture",
        ])
        .arg(&input)
        .current_dir(home);
    if let Err(reason) = exec_with_private_stdin(&input, &mut child) {
        use std::io::Write as _;
        writeln!(std::io::stderr().lock(), "{reason}").expect("write wrapper diagnostic");
        std::process::exit(1);
    }
    panic!("wrapper returned without replacing the process");
}
