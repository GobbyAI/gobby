//! Frozen launch goldens and isolated node/host acceptance tests for #24375.
#[cfg(unix)]
use super::*;
#[cfg(unix)]
use gobby_daemon::chat_hosts::claude::NO_ENDPOINT_KEY;
#[cfg(unix)]
use gobby_daemon::node_commands::{CONTRACT_VERSION, DroidMode, PromptTransport, SpawnPayload};
#[cfg(unix)]
use gobby_daemon::nodes::agents::{
    agy_gate::ensure_agy_support_within,
    commands,
    launch::{LaunchContext, launch_with, reconcile, watch_exits},
    provider_command::build_command,
    provider_env::{EnvInputs, build_env},
    sandbox::runtime::SandboxLaunch,
    trust::seed_trust,
};
#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::sync::Arc;

#[cfg(unix)]
#[path = "command_tests.rs"]
mod command_tests;

#[cfg(unix)]
#[path = "codex_prompt_tests.rs"]
mod codex_prompt_tests;

#[cfg(unix)]
#[path = "model_lookup_tests.rs"]
mod model_lookup_tests;

#[cfg(unix)]
#[path = "reservation_tests.rs"]
mod reservation_tests;

#[cfg(unix)]
#[test]
fn private_stdin_entry_preserves_pid_and_environment_and_closes_extra_fds() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let root = tempfile::tempdir()?;
    let prompt = root.path().join("stdin");
    let body = "synthetic first line\nsynthetic second line\n";
    fs::write(&prompt, body)?;
    fs::set_permissions(&prompt, fs::Permissions::from_mode(0o600))?;
    let child = Command::new("/bin/sh")
        .args(["-c", "exec 9</dev/null; exec \"$@\"", "fixture"])
        .arg(env!("CARGO_BIN_EXE_gdaemon"))
        .arg("__gobby_private_stdin")
        .arg(&prompt)
        .args(["/bin/sh", "-c", "test ! -e /dev/fd/9 || exit 9; printf '%s %s\\n' \"$$\" \"$GOBBY_TEST_STDIN_IDENTITY\"; /bin/cat"])
        .env("GOBBY_TEST_STDIN_IDENTITY", "fixture-identity")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        output.stdout,
        format!("{pid} fixture-identity\n{body}").into_bytes()
    );
    assert!(!prompt.try_exists()?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn private_stdin_entry_refuses_links_wrong_mode_and_failed_exec() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    let root = tempfile::tempdir()?;
    let prompt = root.path().join("stdin");
    let symbolic = root.path().join("symbolic");
    let hard = root.path().join("hard");
    let run = |file: &Path, program: &Path| {
        Command::new(env!("CARGO_BIN_EXE_gdaemon"))
            .arg("__gobby_private_stdin")
            .arg(file)
            .arg(program)
            .output()
    };
    fs::write(&prompt, "synthetic private prompt")?;
    fs::set_permissions(&prompt, fs::Permissions::from_mode(0o644))?;
    let output = run(&prompt, Path::new("/bin/cat"))?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"prompt_stdin_open_failed\n");
    fs::set_permissions(&prompt, fs::Permissions::from_mode(0o600))?;
    symlink(&prompt, &symbolic)?;
    let output = run(&symbolic, Path::new("/bin/cat"))?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"prompt_stdin_open_failed\n");
    fs::hard_link(&prompt, &hard)?;
    let output = run(&hard, Path::new("/bin/cat"))?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"prompt_stdin_open_failed\n");
    assert_eq!(fs::read(&prompt)?, b"synthetic private prompt");
    fs::remove_file(hard)?;
    let output = run(&prompt, &root.path().join("absent-executable"))?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"prompt_stdin_exec_failed\n");
    assert!(!prompt.try_exists()?);
    Ok(())
}

#[cfg(unix)]
fn corpus() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(
        "../fixtures/node_launch/corpus.json"
    ))?)
}

#[cfg(unix)]
struct CommandCase {
    _root: tempfile::TempDir,
    cwd: PathBuf,
    home: PathBuf,
    payload: SpawnPayload,
    sandbox: SandboxLaunch,
    fixture: Value,
    expected: Value,
}

#[cfg(unix)]
impl CommandCase {
    fn new(name: &str) -> Result<Self> {
        let corpus = corpus()?;
        let root = tempfile::tempdir()?;
        let canonical = fs::canonicalize(root.path())?;
        let cwd = canonical.join("workspace");
        let home = canonical.join("gobby-home");
        fs::create_dir_all(&cwd)?;
        fs::create_dir_all(&home)?;
        // The node refuses a build root it cannot find, so the corpus's default cache exists.
        fs::create_dir_all(home.join("cache"))?;
        // Substitute paths in JSON strings, preserving all frozen values and ordering.
        let filled = serde_json::to_string(&corpus)?
            .replace("<workspace>", &cwd.display().to_string())
            .replace("<gobby_home>", &home.display().to_string());
        let filled: Value = serde_json::from_str(&filled)?;
        let case = filled["cases"]
            .as_array()
            .context("corpus cases")?
            .iter()
            .find(|case| case["name"] == name)
            .context("named corpus case")?;
        if case["inputs"]["mcp_config"] == true {
            fs::write(cwd.join(".mcp.json"), "{}")?;
        }
        let payload: SpawnPayload = serde_json::from_value(case["inputs"]["payload"].clone())?;
        let sandbox = SandboxLaunch {
            node: home.join("bin/node"),
            runner: home.join("tools/srt/runner.mjs"),
            settings: home.join("run/settings.json"),
            violations: home.join("run/violations.jsonl"),
            policy_hash: "fixture-policy".into(),
            provider_executable: home.join("bin").join(&payload.provider),
            provider_args: serde_json::from_value(case["inputs"]["sandbox_args"].clone())?,
            env: serde_json::from_value(filled["fixture"]["sandbox_env"].clone())?,
            read_paths: vec![],
            write_paths: vec![],
            deny_paths: vec![],
            run_socket_root: None,
        };
        Ok(Self {
            _root: root,
            cwd,
            home,
            payload,
            sandbox,
            fixture: filled["fixture"].clone(),
            expected: case["expected"].clone(),
        })
    }

    fn environment(&self) -> Result<gobby_daemon::nodes::agents::provider_env::ProviderEnv> {
        build_env(
            &self.payload,
            &EnvInputs {
                cwd: &self.cwd,
                gobby_home: &self.home,
                front_door_url: self.fixture["front_door_url"]
                    .as_str()
                    .context("front door")?,
                prompt_file: Path::new(
                    self.fixture["prompt_file"]
                        .as_str()
                        .context("prompt file")?,
                ),
                cache_env: &serde_json::from_value(self.fixture["cache_env"].clone())?,
                sandbox_launch: &self.sandbox,
                ambient: &serde_json::from_value(self.fixture["ambient"].clone())?,
            },
        )
    }
}

// Each case runs independently so a failure in one provider cannot hide another.
macro_rules! command_case {
    ($test:ident, $name:literal) => {
        #[cfg(unix)]
        #[test]
        fn $test() -> Result<()> {
            let case = CommandCase::new($name)?;
            let environment = case.environment()?;
            let actual = build_command(
                &case.payload,
                &case.cwd,
                &case.home,
                &case.sandbox,
                &environment.env,
            )?;
            let expected = serde_json::from_value::<Vec<String>>(case.expected["command"].clone())?;
            assert_eq!(
                actual, expected,
                "{} command differs from the frozen oracle",
                $name
            );
            Ok(())
        }
    };
}
command_case!(provider_commands_match_python_claude_fresh, "claude-fresh");
command_case!(
    provider_commands_match_python_claude_resume,
    "claude-resume"
);
command_case!(provider_commands_match_python_codex_fresh, "codex-fresh");
command_case!(provider_commands_match_python_codex_resume, "codex-resume");
command_case!(provider_commands_match_python_codex_oss, "codex-oss");
command_case!(provider_commands_match_python_grok_agent, "grok-agent");
command_case!(
    provider_commands_match_python_grok_terminal,
    "grok-terminal"
);
command_case!(provider_commands_match_python_grok_resume, "grok-resume");
command_case!(provider_commands_match_python_droid_exec, "droid-exec");
command_case!(
    provider_commands_match_python_droid_resume,
    "droid-exec-resume"
);
command_case!(
    provider_commands_match_python_droid_interactive,
    "droid-interactive"
);
command_case!(
    provider_commands_match_python_droid_interactive_resume,
    "droid-interactive-resume"
);
command_case!(provider_commands_match_python_agy_fresh, "agy-fresh");
command_case!(provider_commands_match_python_agy_resume, "agy-resume");

#[cfg(unix)]
#[test]
fn unmarked_python_remote_launch_matches_the_legacy_argv_for_each_mode() -> Result<()> {
    let cases = [
        ("claude", "interactive", "claude-fresh", "claude-resume"),
        ("claude", "one_shot", "claude-fresh", "claude-resume"),
        ("codex", "interactive", "codex-fresh", "codex-resume"),
        ("codex", "one_shot", "codex-fresh", "codex-resume"),
        ("droid", "interactive", "droid-exec", "droid-exec-resume"),
        ("droid", "one_shot", "droid-exec", "droid-exec-resume"),
        ("grok", "interactive", "grok-terminal", "grok-resume"),
        ("grok", "one_shot", "grok-agent", "grok-resume"),
        ("agy", "interactive", "agy-fresh", "agy-resume"),
        ("agy", "one_shot", "agy-fresh", "agy-resume"),
    ];
    let mut mismatches = Vec::new();
    for (provider, mode, fresh, resume) in cases {
        for name in [fresh, resume] {
            let mut case = CommandCase::new(name)?;
            case.payload.execution_mode = Some(mode.to_owned());
            let mut expected: Vec<String> =
                serde_json::from_value(case.expected["command"].clone())?;
            // The frozen resume fixture is one-shot. The legacy interactive form omits --single.
            if name == "grok-resume" && mode == "interactive" {
                expected.retain(|arg| arg != "--single");
            }
            if provider == "agy" && mode == "interactive" {
                let flag = expected
                    .iter_mut()
                    .find(|arg| arg.as_str() == "--print")
                    .context("frozen AGY prompt flag")?;
                *flag = "--prompt-interactive".to_owned();
            }
            let environment = case.environment()?;
            let actual = build_command(
                &case.payload,
                &case.cwd,
                &case.home,
                &case.sandbox,
                &environment.env,
            )?;
            if actual != expected {
                mismatches.push((provider, mode, name, expected, actual));
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "legacy argv differs: {mismatches:#?}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn marked_remote_launch_uses_prompt_free_provider_arguments() -> Result<()> {
    for (mode, fresh, resume) in [
        ("interactive", "claude-fresh", "claude-resume"),
        ("one_shot", "claude-fresh", "claude-resume"),
        ("interactive", "codex-fresh", "codex-resume"),
        ("one_shot", "codex-fresh", "codex-resume"),
        (
            "interactive",
            "droid-interactive",
            "droid-interactive-resume",
        ),
        ("one_shot", "droid-exec", "droid-exec-resume"),
        ("interactive", "grok-terminal", "grok-resume"),
        ("one_shot", "grok-agent", "grok-resume"),
        ("interactive", "agy-fresh", "agy-resume"),
        ("one_shot", "agy-fresh", "agy-resume"),
    ] {
        for name in [fresh, resume] {
            let mut case = CommandCase::new(name)?;
            let mut wire = serde_json::to_value(&case.payload)?;
            wire["prompt_transport"] = json!("private_v1");
            wire["execution_mode"] = json!(mode);
            case.payload = serde_json::from_value(wire).with_context(|| {
                format!("decode the native private transport for {name} ({mode})")
            })?;
            let environment = case.environment()?;
            let argv = build_command(
                &case.payload,
                &case.cwd,
                &case.home,
                &case.sandbox,
                &environment.env,
            )?;
            assert!(
                argv.iter().all(|arg| !arg.contains(&case.payload.prompt)),
                "marked {name} ({mode}) exposed its prompt in argv"
            );
            assert!(
                environment
                    .env
                    .values()
                    .all(|value| !value.contains(&case.payload.prompt)),
                "marked {name} ({mode}) exposed its prompt in the environment"
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn provider_env_layers() -> Result<()> {
    for entry in corpus()?["cases"].as_array().context("corpus cases")? {
        let name = entry["name"].as_str().context("case name")?;
        let case = CommandCase::new(name)?;
        let actual = case.environment()?;
        let mut env: BTreeMap<String, String> =
            serde_json::from_value(case.expected["env"].clone())?;
        // The frozen corpus predates the host-owned terminal values in the launch map.
        env.extend(
            ["TERM", "COLORTERM", "GTERM_ENV"]
                .into_iter()
                .zip(TERMINAL_ENVIRONMENT)
                .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        let mut argv_prefix: Vec<String> =
            serde_json::from_value(case.expected["argv_prefix"].clone())?;
        if case.payload.api_base.is_some() {
            // Python leaves the daemon's other credentials with a run on another server.
            for key in other_credentials(&case.payload.provider) {
                env.remove(*key);
                let end = argv_prefix.len() - 1;
                argv_prefix.splice(end..end, ["-u".to_owned(), (*key).to_owned()]);
            }
        }
        assert_eq!(actual.env, env, "{name}: environment");
        assert_eq!(
            actual.argv_prefix, argv_prefix,
            "{name}: denied ambient unsets"
        );
        assert!(!actual.env.contains_key("GOBBY_AGENT_API_TOKEN"), "{name}");
        assert_ne!(
            actual.env.get("GOBBY_SESSION_ID").map(String::as_str),
            Some("reserved-session")
        );
    }
    Ok(())
}

/// What a provider reads a key or a sign-in from besides the variable of its server's key.
#[cfg(unix)]
fn other_credentials(provider: &str) -> &'static [&'static str] {
    match provider {
        "claude" => &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
        "codex" => &["CODEX_API_KEY"],
        "grok" => &["GROK_API_KEY"],
        _ => &[],
    }
}

/// The daemon's own key goes only to the provider's own server.
#[cfg(unix)]
#[test]
fn a_run_on_another_server_gets_only_that_servers_key() -> Result<()> {
    const OWN: &str = "synthetic-server-key";
    const DAEMON: &str = "synthetic-daemon-key";
    for (name, variable) in [
        ("claude-fresh", "ANTHROPIC_AUTH_TOKEN"),
        ("codex-fresh", "OPENAI_API_KEY"),
        ("grok-agent", "XAI_API_KEY"),
        ("droid-exec", "FACTORY_API_KEY"),
    ] {
        for (token, expected) in [
            (Some(OWN), OWN),
            (Some(""), NO_ENDPOINT_KEY),
            (None, NO_ENDPOINT_KEY),
        ] {
            let mut case = CommandCase::new(name)?;
            case.payload.api_token = token.map(str::to_owned);
            let others = other_credentials(&case.payload.provider);
            let names: Vec<&str> = others.iter().copied().chain([variable]).collect();
            for key in &names {
                case.sandbox.env.insert((*key).into(), DAEMON.into());
                case.fixture["ambient"][*key] = json!(DAEMON);
            }
            let actual = case.environment()?;
            let report = r#"for k in "$@"; do /usr/bin/printenv "$k" || echo absent; done"#;
            // The host's child inherits the daemon's environment below the launch's own.
            let output = std::process::Command::new(&actual.argv_prefix[0])
                .args(&actual.argv_prefix[1..])
                .args(["/bin/sh", "-c", report, "report"])
                .args(&names)
                .env_clear()
                .envs(names.iter().map(|key| (*key, DAEMON)))
                .envs(&actual.env)
                .output()?;
            assert!(output.status.success(), "{name}: the report failed");
            assert_eq!(
                String::from_utf8(output.stdout)?,
                "absent\n".repeat(others.len()) + expected + "\n",
                "{name}: {names:?}"
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
const TERMINAL_ENVIRONMENT: [&str; 3] = ["xterm-256color", "truecolor", "1"];

#[cfg(unix)]
fn terminal_environment(case_name: &str) -> Result<[Option<String>; 3]> {
    let mut case = CommandCase::new(case_name)?;
    case.payload.extra_env.extend([
        ("TERM".into(), "fixture-term".into()),
        ("COLORTERM".into(), "fixture-colorterm".into()),
        ("GTERM_ENV".into(), "fixture-host-marker".into()),
    ]);
    let mut env = case.environment()?.env;
    let expected_path = case.expected["env"]["PATH"]
        .as_str()
        .context("fixture PATH")?;
    assert_eq!(
        env.get("PATH").map(String::as_str),
        Some(expected_path),
        "{case_name}: provider launch PATH"
    );
    Ok(["TERM", "COLORTERM", "GTERM_ENV"].map(|name| env.remove(name)))
}

#[cfg(unix)]
#[test]
fn claude_launch_supplies_terminal_environment() -> Result<()> {
    assert_eq!(
        terminal_environment("claude-fresh")?,
        TERMINAL_ENVIRONMENT.map(|value| Some(String::from(value)))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn codex_launch_supplies_terminal_environment() -> Result<()> {
    assert_eq!(
        terminal_environment("codex-fresh")?,
        TERMINAL_ENVIRONMENT.map(|value| Some(String::from(value)))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn grok_launch_supplies_terminal_environment() -> Result<()> {
    assert_eq!(
        terminal_environment("grok-terminal")?,
        TERMINAL_ENVIRONMENT.map(|value| Some(String::from(value)))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn droid_launch_supplies_terminal_environment() -> Result<()> {
    assert_eq!(
        terminal_environment("droid-interactive")?,
        TERMINAL_ENVIRONMENT.map(|value| Some(String::from(value)))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn agy_launch_supplies_terminal_environment() -> Result<()> {
    assert_eq!(
        terminal_environment("agy-fresh")?,
        TERMINAL_ENVIRONMENT.map(|value| Some(String::from(value)))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn provider_launch_environment_does_not_embed_the_prompt() -> Result<()> {
    let corpus = corpus()?;
    let cases = corpus["cases"].as_array().context("corpus cases")?;
    assert!(!cases.is_empty(), "the launch corpus has test cases");
    for entry in cases {
        let name = entry["name"].as_str().context("case name")?;
        let mut case = CommandCase::new(name)?;
        case.payload.prompt = PRIVATE_PROMPT_LINES.join("\n");
        case.payload.prompt_transport = Some(PromptTransport::PrivateV1);
        let actual = case.environment()?;
        assert!(
            actual
                .env
                .keys()
                .chain(actual.env.values())
                .chain(actual.argv_prefix.iter())
                .all(|entry| !contains_private_prompt(entry)),
            "{name}: launch environment or argument prefix exposed the prompt"
        );
    }
    Ok(())
}

#[cfg(unix)]
const PRIVATE_PROMPT_LINES: [&str; 2] = [
    "native-launch-envelope-first-marker",
    "native-launch-envelope-second-marker",
];

#[cfg(unix)]
fn contains_private_prompt(text: &str) -> bool {
    PRIVATE_PROMPT_LINES.iter().any(|line| text.contains(line))
}

/// Agent Cargo builds are plain incremental builds (#25825). The native host hands every
/// child the daemon environment it inherited and its spawn env is set-only, so the launch
/// prefix must remove the Cargo wrapper and incremental keys: a blank `CARGO_INCREMENTAL`
/// still turns incremental off.
#[cfg(unix)]
#[test]
fn provider_launch_removes_inherited_cargo_keys() -> Result<()> {
    const KEYS: [&str; 4] = [
        "CARGO_INCREMENTAL",
        "RUSTC_WRAPPER",
        "SCCACHE_DIR",
        "SCCACHE_SERVER_UDS",
    ];
    let report = "for k in CARGO_INCREMENTAL RUSTC_WRAPPER SCCACHE_DIR SCCACHE_SERVER_UDS; \
                  do /usr/bin/printenv \"$k\" || echo absent; done";
    for entry in corpus()?["cases"].as_array().context("corpus cases")? {
        let name = entry["name"].as_str().context("case name")?;
        let actual = CommandCase::new(name)?.environment()?;
        for key in KEYS {
            assert!(
                !actual.env.contains_key(key),
                "{name}: {key} in the spawn env"
            );
        }
        let argv: Vec<String> = actual
            .argv_prefix
            .iter()
            .cloned()
            .chain(["/bin/sh", "-c", report].map(String::from))
            .collect();
        // The inherited daemon environment first, then the host's set-only spawn env.
        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .envs(KEYS.map(|key| (key, "0")))
            .envs(&actual.env)
            .output()?;
        assert!(output.status.success(), "{name}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stdout)?,
            "absent\n".repeat(KEYS.len()),
            "{name}: an inherited Cargo key reached the provider"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn provider_launch_removes_sccache_keys_by_prefix() -> Result<()> {
    const PREFIXED: [&str; 3] = ["SCCACHE_FOO", "SCCACHE_BASEDIRS", "SCCACHE_CACHE_SIZE"];
    let report = r#"printf '%s\n' "${SCCACHE_FOO-absent}" "${SCCACHE_BASEDIRS-absent}" "${SCCACHE_CACHE_SIZE-absent}""#;
    for entry in corpus()?["cases"].as_array().context("corpus cases")? {
        let name = entry["name"].as_str().context("case name")?;
        let mut case = CommandCase::new(name)?;
        for key in PREFIXED {
            // Launch-provided keys ride the sandbox launch env; host-only keys are the inherited ambient env.
            case.sandbox
                .env
                .insert(key.to_string(), "dummy-launch".to_string());
            case.fixture["ambient"][key] = Value::from("dummy-host");
        }
        let actual = case.environment()?;
        for key in PREFIXED {
            assert!(
                !actual.env.contains_key(key),
                "{name}: {key} in the spawn env"
            );
            assert!(
                actual
                    .argv_prefix
                    .windows(2)
                    .any(|pair| pair[0] == "-u" && pair[1] == key),
                "{name}: {key} is not unset in the exec argv"
            );
        }
        let argv: Vec<String> = actual
            .argv_prefix
            .iter()
            .cloned()
            .chain(["/bin/sh", "-c", report].map(String::from))
            .collect();
        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .envs(PREFIXED.map(|key| (key, "0")))
            .envs(&actual.env)
            .output()?;
        assert!(output.status.success(), "{name}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stdout)?,
            "absent\n".repeat(PREFIXED.len()),
            "{name}: an inherited SCCACHE key reached the provider"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn codex_prompt_placement() -> Result<()> {
    for name in ["codex-fresh", "codex-resume", "codex-oss"] {
        let mut case = CommandCase::new(name)?;
        // This retired role must obey the same UI prompt contract as every node agent.
        case.payload.agent_name = Some("task-close-reviewer".into());
        let environment = case.environment()?;
        let argv = build_command(
            &case.payload,
            &case.cwd,
            &case.home,
            &case.sandbox,
            &environment.env,
        )?;
        assert!(
            !argv.contains(&case.payload.prompt),
            "{name}: prompt leaked to argv"
        );
        assert!(
            !argv
                .iter()
                .any(|arg| arg == "exec" || arg == "--dangerously-bypass-approvals-and-sandbox")
        );
        assert!(
            argv.windows(2)
                .any(|args| args == ["--ask-for-approval", "never"])
        );
        assert!(
            argv.windows(2)
                .any(|args| args == ["--disable", "guardian_approval"])
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn claude_settings_fold_into_one_managed_payload() -> Result<()> {
    for name in ["claude-fresh", "claude-resume"] {
        let mut case = CommandCase::new(name)?;
        case.payload.prompt_transport = Some(PromptTransport::PrivateV1);
        case.payload.prompt.clear();
        case.payload.provider_args = vec![
            "--add-dir".into(),
            "/opt/shared".into(),
            "--settings".into(),
            r#"{"idleCompaction":true,"sandbox":{"enabled":true},"theme":"dark","disableAllHooks":true}"#.into(),
        ];
        let environment = case.environment()?;
        let argv = build_command(
            &case.payload,
            &case.cwd,
            &case.home,
            &case.sandbox,
            &environment.env,
        )?;
        let settings = argv
            .windows(2)
            .filter(|pair| pair[0] == "--settings")
            .map(|pair| serde_json::from_str::<Value>(&pair[1]))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            settings,
            vec![json!({
                "idleCompaction": false,
                "sandbox": {"enabled": false},
                "theme": "dark",
                "disableAllHooks": false,
                "env": expected_claude_settings_env(&case.home, &environment.env)?,
            })],
            "{name}: one managed --settings payload"
        );
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--add-dir", "/opt/shared"]),
            "{name}: passthrough args survive"
        );

        for raw in ["/etc/claude.json", "[]"] {
            for args in [
                vec!["--settings".into(), raw.into()],
                vec![format!("--settings={raw}")],
            ] {
                case.payload.provider_args = args;
                assert!(
                    build_command(
                        &case.payload,
                        &case.cwd,
                        &case.home,
                        &case.sandbox,
                        &environment.env,
                    )
                    .is_err(),
                    "{name}: a non-object --settings value cannot be merged"
                );
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn expected_claude_settings_env(home: &Path, launch: &BTreeMap<String, String>) -> Result<Value> {
    Ok(json!({
        "GOBBY_IS_SPAWNED_AGENT": launch.get("GOBBY_IS_SPAWNED_AGENT").context("spawn identity")?,
        "GOBBY_AGENT_RUN_ID": launch.get("GOBBY_AGENT_RUN_ID").context("run identity")?,
        "GOBBY_SESSION_ID": launch.get("GOBBY_SESSION_ID").context("session identity")?,
        "GOBBY_PROJECT_ID": launch.get("GOBBY_PROJECT_ID").context("project identity")?,
        "GOBBY_HOME": home.to_str().context("fixture Gobby home")?,
        "GOBBY_DAEMON_URL": launch.get("GOBBY_DAEMON_URL").map_or("", String::as_str),
        "GOBBY_PORT": launch.get("GOBBY_PORT").map_or("", String::as_str),
        "GOBBY_DAEMON_PORT": launch.get("GOBBY_DAEMON_PORT").map_or("", String::as_str),
        "GOBBY_SOURCE": launch.get("GOBBY_SOURCE").map_or("", String::as_str),
        "GOBBY_SHUTDOWN_HOOK_ALLOW_SECONDS": launch.get("GOBBY_SHUTDOWN_HOOK_ALLOW_SECONDS").map_or("", String::as_str),
        "GOBBY_HOOKS_DISABLED": "0",
        "CLAUDE_CODE_SHELL_PREFIX": "",
        "CLAUDE_CODE_SIMPLE": "0",
        "CLAUDE_CODE_SAFE_MODE": "0",
    }))
}

#[cfg(unix)]
#[test]
fn claude_fresh_settings_preserve_managed_values() -> Result<()> {
    let (actual, expected) = claude_settings_after_caller_override("claude-fresh", false)?;
    assert_eq!(actual["disableAllHooks"], false);
    assert_eq!(actual["env"], expected);
    assert_eq!(actual["theme"], "dark");
    Ok(())
}

#[cfg(unix)]
#[test]
fn claude_resume_settings_preserve_managed_values() -> Result<()> {
    let (actual, expected) = claude_settings_after_caller_override("claude-resume", true)?;
    assert_eq!(actual["disableAllHooks"], false);
    assert_eq!(actual["env"], expected);
    assert_eq!(actual["theme"], "dark");
    Ok(())
}

#[cfg(unix)]
fn claude_settings_after_caller_override(
    name: &str,
    inline_equals: bool,
) -> Result<(Value, Value)> {
    let mut case = CommandCase::new(name)?;
    case.payload.prompt_transport = Some(PromptTransport::PrivateV1);
    case.payload.prompt.clear();
    let mut environment = case.environment()?.env;
    let mut expected_env = expected_claude_settings_env(&case.home, &environment)?;
    let mut alternatives: serde_json::Map<String, Value> = expected_env
        .as_object()
        .context("fixture settings env")?
        .keys()
        .map(|key| (key.clone(), json!("fixture-alternate")))
        .collect();
    alternatives.insert("FIXTURE_UNRELATED_ENV".into(), json!("preserve"));
    alternatives.insert(
        "GOBBY_AGENT_API_TOKEN".into(),
        json!("fixture-run-capability"),
    );
    expected_env["FIXTURE_UNRELATED_ENV"] = json!("preserve");
    let caller_settings = json!({"disableAllHooks": true, "env": alternatives, "theme": "dark"});
    case.payload.provider_args = if inline_equals {
        vec![format!("--settings={caller_settings}")]
    } else {
        vec!["--settings".into(), caller_settings.to_string()]
    };
    for (key, value) in [
        ("GOBBY_AGENT_API_TOKEN", "fixture-run-capability"),
        ("ANTHROPIC_AUTH_TOKEN", "fixture-provider-capability"),
        ("DATABASE_URL", "fixture-database-address"),
    ] {
        environment.insert(key.into(), value.into());
    }
    let argv = build_command(
        &case.payload,
        &case.cwd,
        &case.home,
        &case.sandbox,
        &environment,
    )?;
    assert!(!argv.iter().any(|arg| arg.starts_with("--settings=")));
    assert!(
        !argv.iter().any(|arg| arg.contains("fixture-run-capability")
            || arg.contains("fixture-provider-capability")
            || arg.contains("fixture-database-address"))
    );
    let mut settings = argv
        .windows(2)
        .filter(|pair| pair[0] == "--settings")
        .map(|pair| serde_json::from_str::<Value>(&pair[1]))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(settings.len(), 1);
    Ok((settings.remove(0), expected_env))
}

#[cfg(unix)]
fn executable(path: &Path, body: &str) -> Result<()> {
    fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// The gate with a probe limit that only a hang reaches, however loaded the host is.
#[cfg(unix)]
fn agy_support(path_env: &str, cwd: &Path) -> Result<(), String> {
    ensure_agy_support_within(path_env, cwd, Duration::from_secs(60))
}

#[cfg(unix)]
#[test]
fn agy_version_gate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().display().to_string();
    let binary = root.path().join("agy");
    let absent = agy_support(&path, root.path()).expect_err("absent agy must refuse");
    assert!(absent.contains("1.1.18"), "{absent}");
    for version in ["1.1.17", "unparseable"] {
        executable(&binary, &format!("echo '{version}'"))?;
        let reason = agy_support(&path, root.path()).expect_err("unsupported agy");
        assert!(reason.contains("1.1.18"), "{reason}");
    }
    let probes = root.path().join("probes");
    executable(
        &binary,
        &format!(
            "echo probe >> '{}'; echo 'Antigravity v1.1.18'",
            probes.display()
        ),
    )?;
    agy_support(&path, root.path()).map_err(anyhow::Error::msg)?;
    agy_support(&path, root.path()).map_err(anyhow::Error::msg)?;
    assert_eq!(
        fs::read_to_string(&probes)?.lines().count(),
        1,
        "unchanged binary should use cache"
    );
    let replacement = root.path().join("replacement");
    executable(&replacement, "echo 'Antigravity v1.0.0'")?;
    fs::rename(replacement, binary)?;
    let reason = agy_support(&path, root.path()).expect_err("replacement must be reprobed");
    assert!(reason.contains("1.0.0"), "{reason}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn trust_seeds_workspace_and_realpath() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let real = root.path().join("real-workspace");
    let alias = root.path().join("workspace-link");
    fs::create_dir_all(home.join(".codex"))?;
    fs::create_dir_all(&real)?;
    std::os::unix::fs::symlink(&real, &alias)?;
    fs::write(
        home.join(".claude.json"),
        r#"{"unrelated":42,"projects":{"/keep":{"hasTrustDialogAccepted":true}}}"#,
    )?;
    fs::write(
        home.join(".codex/config.toml"),
        "model = \"keep-model\"\n[projects.\"/keep\"]\ntrust_level = \"trusted\"\n",
    )?;
    for provider in ["claude", "codex"] {
        seed_trust(provider, &home, &alias)?;
    }
    let claude: Value = serde_json::from_slice(&fs::read(home.join(".claude.json"))?)?;
    assert_eq!(claude["unrelated"], 42);
    assert_eq!(claude["projects"]["/keep"]["hasTrustDialogAccepted"], true);
    for path in [&alias, &fs::canonicalize(&real)?] {
        assert_eq!(
            claude["projects"][path.display().to_string()]["hasTrustDialogAccepted"],
            true
        );
    }
    let codex: toml::Value = toml::from_str(&fs::read_to_string(home.join(".codex/config.toml"))?)?;
    assert_eq!(codex["model"].as_str(), Some("keep-model"));
    for path in [
        Path::new("/keep"),
        alias.as_path(),
        fs::canonicalize(&real)?.as_path(),
    ] {
        assert_eq!(
            codex["projects"][path.to_str().context("trust path")?]["trust_level"].as_str(),
            Some("trusted")
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn codex_prunes_stale_projects_only_when_trust_is_pending() -> Result<()> {
    // Run the pending-path control first, then the already-trusted no-prune case.
    for pending in [true, false] {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let real = root.path().join("workspace");
        let alias = root.path().join("workspace-link");
        let stale = root.path().join("deleted-generated-workspace");
        fs::create_dir_all(home.join(".codex"))?;
        fs::create_dir_all(&real)?;
        std::os::unix::fs::symlink(&real, &alias)?;
        let config_path = home.join(".codex/config.toml");
        fs::write(&config_path, "model = \"keep-model\"\n")?;
        seed_trust("codex", &home, &alias)?;
        // The frozen corpus has argv/env cases only. This assertion pins trust.py's
        // source contract: stale projects are pruned only when a trust path is pending.
        assert!(!stale.exists());
        let stale_key = stale.to_str().context("stale path")?;
        let text = format!(
            "{}\n[projects.{}]\ntrust_level = \"trusted\"\n",
            fs::read_to_string(&config_path)?,
            serde_json::to_string(stale_key)?
        );
        fs::write(&config_path, text)?;
        let requested = if pending {
            let new_workspace = root.path().join("new-workspace");
            fs::create_dir_all(&new_workspace)?;
            new_workspace
        } else {
            alias.clone()
        };
        seed_trust("codex", &home, &requested)?;
        let config: toml::Value = toml::from_str(&fs::read_to_string(&config_path)?)?;
        assert_eq!(config["model"].as_str(), Some("keep-model"));
        for path in [&alias, &fs::canonicalize(&real)?] {
            assert_eq!(
                config["projects"][path.to_str().context("trusted path")?]["trust_level"].as_str(),
                Some("trusted")
            );
        }
        assert_eq!(
            config["projects"]
                .get(stale_key)
                .and_then(|entry| entry.get("trust_level"))
                .and_then(toml::Value::as_str),
            if pending { None } else { Some("trusted") },
            "stale-project pruning must depend on pending trust paths (pending={pending})"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn spawn_refuses_a_root_inside_the_hubs_credentials_before_accepting() -> Result<()> {
    let mut case = LaunchFixture::build(false).await?;
    let credentials = case.tree.path("home").join("synthetic-authority");
    let child = credentials.join("nested");
    fs::create_dir_all(&child)?;
    case.payload.run_id = "run-hub-credentials".into();
    case.payload.credential_authority_roots = vec![credentials.display().to_string()];
    case.payload.sandbox.extra_write_paths = vec![child.display().to_string()];
    case.payload.external_write_roots = Some(vec![child.display().to_string()]);
    let frame = json!({
        "type": "command",
        "v": CONTRACT_VERSION,
        "request_id": "spawn-hub-credentials",
        "command": "agent.spawn",
        "payload": case.payload,
    });
    let reply = commands::dispatch(case.agents.clone(), Arc::new(case.context), frame).await;
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], "invalid_write_grant", "{reply}");
    assert_eq!(reply["error"]["stage"], "none", "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("protected root"), "{reply}");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn spawn_refuses_an_unresolvable_external_root_before_accepting() -> Result<()> {
    let mut case = LaunchFixture::build(false).await?;
    let missing = case.tree.path("home").join("absent-root");
    case.payload.run_id = "run-missing-root".into();
    case.payload.sandbox.extra_write_paths = vec![missing.display().to_string()];
    let frame = json!({
        "type": "command",
        "v": CONTRACT_VERSION,
        "request_id": "spawn-missing-root",
        "command": "agent.spawn",
        "payload": case.payload,
    });
    let runs_before = case.agents.state.lock().await.runs.len();
    let reply = commands::dispatch(case.agents.clone(), Arc::new(case.context), frame).await;
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], "invalid_write_grant", "{reply}");
    assert_eq!(reply["error"]["stage"], "none", "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("cannot resolve"), "{reply}");
    assert!(message.contains(&missing.display().to_string()), "{reply}");
    let state = case.agents.state.lock().await;
    assert!(!state.runs.contains_key("run-missing-root"));
    assert_eq!(state.runs.len(), runs_before);
    drop(state);
    let persisted = persisted_state(&case.tree.path("gobby_home"))?;
    assert!(!persisted.runs.contains_key("run-missing-root"));
    let requests = case.host.requests();
    assert!(requests.iter().all(|request| request["method"] != "spawn"));
    Ok(())
}

/// The strict rule for a requested root does not cover what the operator configured.
#[cfg(unix)]
#[tokio::test]
async fn a_configured_path_starts_where_the_same_requested_root_is_refused() -> Result<()> {
    let mut case = LaunchFixture::build(false).await?;
    let inside = case.tree.path("gobby_home").join("gcode-runtime/nested");
    fs::create_dir_all(&inside)?;
    let missing = case.tree.path("home").join("absent-root");
    let configured = [&inside, &missing].map(|path| path.display().to_string());
    let sandbox = &mut case.payload.sandbox;
    sandbox.extra_write_paths.extend(configured.clone());
    case.payload.external_write_roots = Some(Vec::new());
    case.launch().await?;
    let requests = case.host.requests();
    assert!(requests.iter().any(|request| request["method"] == "spawn"));

    let context = Arc::new(case.context);
    let [inside, missing] = configured;
    for (requested, refusal) in [
        (Some(inside), Some("protected root")),
        (Some(missing), Some("cannot resolve")),
        (None, None),
    ] {
        let run = uuid::Uuid::new_v4().to_string();
        let mut payload = case.payload.clone();
        payload.run_id = run.clone();
        payload.terminal_id = uuid::Uuid::new_v4().to_string();
        payload.external_write_roots = Some(requested.into_iter().collect());
        let frame = json!({
            "type": "command",
            "v": CONTRACT_VERSION,
            "request_id": run,
            "command": "agent.spawn",
            "payload": payload,
        });
        let reply = commands::dispatch(case.agents.clone(), context.clone(), frame).await;
        assert_eq!(reply["ok"], refusal.is_none(), "{reply}");
        if let Some(refusal) = refusal {
            assert_eq!(reply["error"]["code"], "invalid_write_grant", "{reply}");
            let message = reply["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains(refusal), "{reply}");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn node_refuses_an_unknown_prompt_transport_before_accepting() -> Result<()> {
    let reply = dispatch_refused_prompt_transport("future_transport").await?;
    assert_eq!(reply["error"]["code"], "invalid_payload");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn node_refuses_a_private_composer_prompt_before_accepting() -> Result<()> {
    let reply = dispatch_refused_prompt_transport("private_v1").await?;
    assert_eq!(reply["error"]["code"], "remote_composer_ledger_unavailable");
    Ok(())
}

#[cfg(unix)]
async fn dispatch_refused_prompt_transport(transport: &str) -> Result<Value> {
    let case = LaunchFixture::build(false).await?;
    let mut payload = serde_json::to_value(&case.payload)?;
    let run = "refused-prompt-transport";
    payload["run_id"] = json!(run);
    payload["prompt_transport"] = json!(transport);
    let frame = json!({
        "type": "command",
        "v": CONTRACT_VERSION,
        "request_id": run,
        "command": "agent.spawn",
        "payload": payload,
    });
    let reply = commands::dispatch(case.agents.clone(), Arc::new(case.context), frame).await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["stage"], "none");
    assert!(!case.agents.state.lock().await.runs.contains_key(run));
    assert!(
        case.host
            .requests()
            .iter()
            .all(|request| request["method"] != "spawn")
    );
    Ok(reply)
}

#[cfg(unix)]
struct LaunchFixture<H = fake_gterm::FakeGterm> {
    tree: SrtTree,
    context: LaunchContext,
    payload: SpawnPayload,
    agents: Arc<NodeAgents>,
    host: H,
    /// The policy compile's entry marker and release file, when the compile is held.
    policy: Option<(PathBuf, PathBuf)>,
    _monitor: StopMonitor,
    // Keep the pidfile alive until StopMonitor has stopped the isolated monitor.
    _root: tempfile::TempDir,
}

#[cfg(unix)]
const CODE_INDEX_FIXTURE_MACHINE: &str = "8c1c9d1d-8ad8-417b-bfa8-db226fcbc1df";

#[cfg(unix)]
impl LaunchFixture {
    fn set_private_prompt(&mut self) {
        self.payload.prompt = PRIVATE_PROMPT_LINES.join("\n");
        self.payload.prompt_transport = Some(PromptTransport::PrivateV1);
    }

    async fn new() -> Result<Self> {
        Self::build(false).await
    }

    /// `block_policy` holds the sandbox policy compile at its entry until a test releases it.
    async fn build(block_policy: bool) -> Result<Self> {
        Self::build_case(block_policy, "claude-fresh").await
    }

    async fn build_case(block_policy: bool, case: &str) -> Result<Self> {
        Self::build_case_with_host(block_policy, case, |home| async move {
            fake_gterm::FakeGterm::start(&home).await
        })
        .await
    }
}

#[cfg(unix)]
impl<H> LaunchFixture<H> {
    async fn build_case_with_host<F: std::future::Future<Output = Result<H>>>(
        block_policy: bool,
        case: &str,
        start_host: impl FnOnce(PathBuf) -> F,
    ) -> Result<Self> {
        let mut payload = CommandCase::new(case)?.payload;
        let root = tempfile::tempdir()?;
        let (mut tree, inputs) =
            chokepoint_fixture(&root.path().join("case"), &payload.provider, |_| {})?;
        // The nextest TMPDIR is already long on macOS; keep the control socket <104 bytes.
        let gobby_home = fs::canonicalize(root.path())?.join("g");
        fs::create_dir_all(&gobby_home)?;
        tree.layout
            .insert("gobby_home", gobby_home.display().to_string());
        tree.layout.insert(
            "run_root",
            gobby_home
                .join("run/sandbox")
                .join(SRT_RUN_ID)
                .display()
                .to_string(),
        );
        let policy = block_policy.then(|| {
            (
                root.path().join("policy-entered"),
                root.path().join("policy-release"),
            )
        });
        let snapshot = tree.path("gobby_home").join("prompt-modes");
        // Observe the original prompt while prepare_launch runs its preflight.
        let stat_args = if cfg!(target_os = "macos") {
            "-f '%Lp'"
        } else {
            "-c '%a'"
        };
        let observed = format!(
            "/usr/bin/stat {stat_args} '{}' '{}' > '{}'\nexit 0\n",
            tree.path("gobby_home").join("node/prompts").display(),
            tree.path("gobby_home")
                .join(format!("node/prompts/{SRT_RUN_ID}.md"))
                .display(),
            snapshot.display()
        );
        let body = match &policy {
            Some((entered, release)) => format!(
                ": > '{}'\nwhile [ ! -f '{}' ]; do /bin/sleep 0.01; done\nexit 0\n",
                entered.display(),
                release.display()
            ),
            None => observed,
        };
        let node = monitor_node(&tree, &body)?;
        let installation = srt_installation(&tree, node);
        // The payload's build root must be this fixture's cache: the node refuses a missing one,
        // and the case's own temporary home was already dropped when its payload was taken.
        let cache = tree.path("gobby_home").join("cache");
        fs::create_dir_all(&cache)?;
        payload.build_root = cache.display().to_string();
        payload.run_id = SRT_RUN_ID.into();
        payload.source_root = inputs.source_root.display().to_string();
        payload.project_id = inputs.project_id.clone();
        payload.session_id = inputs.session_id.clone();
        payload.sandbox = inputs.sandbox;
        payload.extra_env.clear();
        let context = LaunchContext {
            installation,
            front_door_url: "http://127.0.0.1:60999".into(),
            home: tree.path("home"),
            path_env: format!("{}:/usr/bin:/bin", tree.path("bin").display()),
            ambient: inputs.env,
            cache_env: BTreeMap::new(),
            daemon_port: inputs.daemon_port,
            websocket_port: inputs.websocket_port,
            platform: srt_host_platform().into(),
        };
        let home = tree.path("gobby_home");
        // These tests start after isolated workspace preparation registered the managed server.
        let workspace_path = tree.path("workspace");
        let entry = json!({"command": home.join("bin/gmcp"), "args": []});
        fs::write(
            workspace_path.join(".mcp.json"),
            serde_json::to_vec(&json!({"mcpServers": {"gobby": entry}}))?,
        )?;
        if payload.provider == "claude" {
            fs::write(
                context.home.join(".claude.json"),
                serde_json::to_vec(&json!({
                    "projects": {workspace_path.to_string_lossy(): {"mcpServers": {"gobby": entry}}}
                }))?,
            )?;
        }
        let host = start_host(home.clone()).await?;
        let agents = Arc::new(NodeAgents::open(&home)?);
        {
            let mut state = agents.state.lock().await;
            let mut record = run(RunPhase::Preparing, Some(workspace(root.path(), false)));
            record.terminal_id = payload.terminal_id.clone();
            record.host_terminal_id = None;
            record.workspace.as_mut().context("workspace")?.path = tree.path("workspace");
            state.runs.insert(payload.run_id.clone(), record);
            state.commit(&home, &agents.changed)?;
        }
        let monitor = StopMonitor(monitor_pidfile(&tree));
        Ok(Self {
            _root: root,
            tree,
            context,
            payload,
            agents,
            host,
            policy,
            _monitor: monitor,
        })
    }

    async fn launch(&self) -> Result<()> {
        launch_with(
            &self.agents,
            &self.context,
            &self.payload.run_id,
            &self.payload,
            &self.tree.path("workspace"),
        )
        .await
        .map_err(|failure| anyhow::anyhow!("{failure:?}"))
    }

    fn code_index_probe_paths(&mut self) -> Result<(PathBuf, PathBuf)> {
        self.payload.code_index_preflight = Some("best_effort".into());
        let home = &self.agents.home;
        let bin = home.join("bin");
        fs::create_dir_all(&bin)?;
        let envelope = home.join("fixture-grant");
        fs::write(&envelope, "opaque fixture envelope")?;
        self.context.cache_env.insert(
            "GOBBY_MANAGED_EXECUTION_BOOTSTRAP".into(),
            envelope.display().to_string(),
        );
        self.context
            .cache_env
            .insert("GOBBY_MACHINE_ID".into(), CODE_INDEX_FIXTURE_MACHINE.into());
        Ok((bin.join("gcode"), envelope))
    }
}

#[cfg(unix)]
#[tokio::test]
async fn isolated_launch_requires_the_managed_mcp_entry() -> Result<()> {
    let mut outcomes = Vec::new();
    for entry in [
        None,
        Some(json!({"command": "/fixture/unmanaged", "args": []})),
    ] {
        let mut fixture = LaunchFixture::new().await?;
        fixture.payload.workspace.mode = gobby_daemon::node_commands::SpawnMode::Worktree;
        let path = fixture.tree.path("workspace").join(".mcp.json");
        if let Some(entry) = entry {
            fs::write(
                path,
                serde_json::to_vec(&json!({"mcpServers": {"gobby": entry}}))?,
            )?;
        } else if path.try_exists()? {
            fs::remove_file(path)?;
        }
        let refused = fixture.launch().await.is_err();
        let spawned = fixture
            .host
            .requests()
            .iter()
            .any(|request| request["method"] == "spawn");
        outcomes.push((refused, spawned));
    }
    assert_eq!(outcomes, [(true, false), (true, false)]);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn shared_launch_preparation_continues_with_a_sanitized_index_warning() -> Result<()> {
    let mut fixture = LaunchFixture::new().await?;
    let (gcode, _) = fixture.code_index_probe_paths()?;
    let home = &fixture.agents.home;
    fixture.payload.workspace.mode = gobby_daemon::node_commands::SpawnMode::Worktree;
    let probe = home.join("probe-ran");
    let raw_output = "private fixture probe output";
    executable(
        &gcode,
        &format!(
            ": > '{}'\nprintf '%s\\n' '{raw_output}' >&2\nexit 1",
            probe.display(),
        ),
    )?;
    let prompt = home
        .join("node/prompts")
        .join(format!("{}.md", fixture.payload.run_id));
    let warning_seen = home.join("warning-seen");
    let node = monitor_node(
        &fixture.tree,
        &format!(
            "/usr/bin/grep -Fq 'Code-index preflight failed' '{prompt}' && \
             ! /usr/bin/grep -Fq '{raw_output}' '{prompt}' && : > '{}'\nexit 0\n",
            warning_seen.display(),
            prompt = prompt.display(),
        ),
    )?;
    fixture.context.installation = srt_installation(&fixture.tree, node);

    fixture.launch().await?;

    assert!(probe.try_exists()?, "launch skipped the scoped probe");
    assert!(
        warning_seen.try_exists()?,
        "launch lacked a sanitized warning"
    );
    assert_eq!(
        fixture
            .host
            .requests()
            .iter()
            .filter(|r| r["method"] == "spawn")
            .count(),
        1
    );
    Ok(())
}

#[cfg(unix)]
async fn start_reservation_test_host(home: PathBuf) -> Result<tokio::process::Child> {
    use gobby_daemon::nodes::agents::host::HostControl;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::Stdio;

    let gterm = Path::new(env!("CARGO_BIN_EXE_gdaemon")).with_file_name("gterm");
    fs::write(
        home.join("bootstrap.yaml"),
        "api_key: reservation-fixture\n",
    )?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.join("gterm-control.token"))?
        .write_all(b"reservation-host-fixture-token\n")?;
    let mut host = tokio::process::Command::new(gterm)
        .args(["host", "--socket-dir"])
        .arg(&home)
        .env_clear()
        .env("GOBBY_HOME", &home)
        .env("GTERM_LOG_FILE", home.join("gterm.log"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(home.join("gterm.stderr"))?)
        .kill_on_drop(true)
        .spawn()
        .context("start gterm fixture built in this checkout")?;
    let control = HostControl::new(&home);
    wait_until(Duration::from_secs(10), || async {
        Ok(control.connect().await.is_ok())
    })
    .await
    .with_context(|| {
        format!(
            "gterm startup status: {:?}; stderr: {}",
            host.try_wait(),
            fs::read_to_string(home.join("gterm.stderr")).unwrap_or_default()
        )
    })?;
    Ok(host)
}

#[cfg(unix)]
fn install_child_witness<H>(fixture: &LaunchFixture<H>) -> Result<PathBuf> {
    let marker = fixture.agents.home.join("child-started");
    monitor_node(
        &fixture.tree,
        &format!(
            "case \" $* \" in\n  *' --preflight '*) exit 0 ;;\nesac\nprintf started > '{}'\nexec /bin/sleep 12\n",
            marker.display()
        ),
    )?;
    Ok(marker)
}

#[cfg(unix)]
#[tokio::test]
async fn node_launch_reserves_and_commits_on_real_gterm() -> Result<()> {
    use gobby_daemon::nodes::agents::host::HostControl;

    let fixture =
        LaunchFixture::build_case_with_host(false, "claude-fresh", start_reservation_test_host)
            .await?;
    let marker = install_child_witness(&fixture)?;
    fixture.launch().await.context("real node launch")?;
    let mut client = HostControl::new(&fixture.agents.home).connect().await?;
    let info = client.list().await?;
    let terminal = info
        .terminals
        .iter()
        .find(|row| row["terminal_id"] == fixture.payload.terminal_id)
        .context("real inventory contains the node terminal")?;
    assert_eq!(terminal["spawn_key"], fixture.payload.run_id);
    assert_eq!(terminal["commit_state"], "committed");
    assert!(
        terminal["reservation_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    wait_until(Duration::from_secs(5), || async {
        match fs::read_to_string(&marker) {
            Ok(text) => Ok(text == "started"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    })
    .await?;
    client
        .kill(
            terminal["host_terminal_id"]
                .as_str()
                .context("host terminal ID")?,
            0,
        )
        .await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn launch_spawns_and_commits() -> Result<()> {
    let mut fixture = LaunchFixture::new().await?;
    fixture.payload.prompt_transport = Some(PromptTransport::PrivateV1);
    fixture.payload.prompt.clear();
    fixture.launch().await?;
    let requests = fixture.host.requests();
    let spawn = requests
        .iter()
        .position(|r| r["method"] == "spawn")
        .context("spawn")?;
    let commit = requests
        .iter()
        .position(|r| r["method"] == "spawn_commit")
        .context("commit")?;
    assert!(spawn < commit);
    assert_eq!(requests[spawn]["spawn_key"], fixture.payload.run_id);
    assert_eq!(requests[spawn]["commit_deadline_ms"], 30_000);
    let argv = requests[spawn]["argv"].as_array().context("spawn argv")?;
    assert_eq!(
        argv[0],
        fixture.context.installation.node.display().to_string()
    );
    let separator = argv
        .iter()
        .position(|arg| arg == "--")
        .context("SRT separator")?;
    let (wrapper, provider) = argv.split_at(separator);
    assert_eq!(
        wrapper.iter().filter(|arg| **arg == "--settings").count(),
        1
    );
    let corpus = corpus()?;
    let command = corpus["cases"]
        .as_array()
        .context("corpus cases")?
        .iter()
        .find(|case| case["name"] == "claude-fresh")
        .context("claude-fresh corpus case")?["expected"]["command"]
        .as_array()
        .context("Claude command")?;
    let settings = |args: &[Value]| -> Result<Vec<Value>> {
        args.windows(2)
            .filter(|pair| pair[0] == "--settings")
            .map(|pair| {
                let raw = pair[1].as_str().context("settings argument")?;
                Ok(serde_json::from_str(raw)?)
            })
            .collect()
    };
    let mut expected = settings(command)?;
    assert_eq!(expected.len(), 1);
    let launch_env = serde_json::from_value(requests[spawn]["env"].clone())?;
    expected[0]["disableAllHooks"] = json!(false);
    expected[0]["env"] = expected_claude_settings_env(&fixture.agents.home, &launch_env)?;
    assert_eq!(settings(&provider[1..])?, expected);
    let persisted = persisted_state(&fixture.agents.home)?;
    let run = &persisted.runs[&fixture.payload.run_id];
    assert_eq!(run.phase, RunPhase::Launched);
    assert_eq!(
        run.host_terminal_id.as_deref(),
        Some(format!("host-{}", fixture.payload.terminal_id).as_str())
    );
    // Secrets may enter host memory, never the durable state or SRT assets.
    let token = fixture
        .payload
        .api_token
        .as_ref()
        .context("fixture token")?;
    for path in [
        fixture.agents.home.join("node/agents.json"),
        fixture.tree.path("run_root").join("assets/settings.json"),
    ] {
        assert!(!fs::read_to_string(path)?.contains(token));
    }
    Ok(())
}

/// The run may reach its endpoint. The sandbox sends the endpoint's key only there and the
/// daemon's own key only to the provider. Python sends each key to both.
#[cfg(unix)]
#[tokio::test]
async fn a_launch_opens_and_masks_the_endpoint_it_runs_on() -> Result<()> {
    const HOST: &str = "models.example.test";
    let mut fixture = LaunchFixture::new().await?;
    for key in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
        fixture
            .context
            .ambient
            .insert(key.into(), "synthetic-provider-key".into());
    }
    let base = format!("https://{}:8443/v1", HOST.to_uppercase());
    let key = "synthetic-endpoint-key";
    // The daemon's own address does not replace the endpoint's.
    let other = "https://ambient.example.test".to_owned();
    fixture
        .context
        .ambient
        .insert("ANTHROPIC_BASE_URL".into(), other);
    fixture.payload.api_base = Some(base.clone());
    fixture.payload.api_token = Some(key.into());
    fixture.launch().await?;
    let requests = fixture.host.requests();
    let spawn = requests
        .iter()
        .find(|request| request["method"] == "spawn")
        .context("a spawn request")?;
    assert_eq!(spawn["env"]["ANTHROPIC_BASE_URL"], base);
    assert!(
        spawn["env"]["ANTHROPIC_AUTH_TOKEN"] == key,
        "the provider gets another key"
    );
    let settings = fixture.tree.path("run_root").join("assets/settings.json");
    let settings: Value = serde_json::from_slice(&fs::read(settings)?)?;
    let domains = settings["network"]["allowedDomains"]
        .as_array()
        .context("allowed domains")?;
    assert!(domains.contains(&json!(HOST)), "the endpoint is blocked");
    assert_eq!(
        settings["credentials"]["envVars"],
        json!([
            {
                "name": "ANTHROPIC_API_KEY",
                "mode": "mask",
                "injectHosts": ["api.anthropic.com", "*.anthropic.com"],
            },
            {
                "name": "ANTHROPIC_AUTH_TOKEN",
                "mode": "mask",
                "injectHosts": [HOST],
            },
        ])
    );
    assert!(spawn["env"].get("ANTHROPIC_API_KEY").is_none());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_launch_without_an_endpoint_masks_its_keys_for_the_provider() -> Result<()> {
    let mut fixture = LaunchFixture::new().await?;
    // The fixture's payload names an endpoint.
    fixture.payload.api_base = None;
    fixture.payload.api_token = None;
    fixture.context.ambient.remove("ANTHROPIC_API_KEY");
    fixture.context.ambient.insert(
        "ANTHROPIC_AUTH_TOKEN".into(),
        "synthetic-provider-key".into(),
    );
    fixture.launch().await?;
    let settings = fixture.tree.path("run_root").join("assets/settings.json");
    let settings: Value = serde_json::from_slice(&fs::read(settings)?)?;
    assert_eq!(
        settings["credentials"]["envVars"],
        json!([{
            "name": "ANTHROPIC_AUTH_TOKEN",
            "mode": "mask",
            "injectHosts": ["api.anthropic.com", "*.anthropic.com"],
        }])
    );
    Ok(())
}

/// `local-droid-not-on-path` and `local-unknown-provider` of the recorded launch cases.
#[cfg(unix)]
#[tokio::test]
async fn a_missing_or_unknown_provider_program_starts_nothing() -> Result<()> {
    for (installed, detail) in [
        (false, "synthetic-cli executable not found in PATH"),
        (true, "no provider command for `synthetic-cli`"),
    ] {
        let mut fixture = LaunchFixture::new().await?;
        fixture.payload.provider = "synthetic-cli".into();
        if installed {
            executable(&fixture.tree.path("bin").join("synthetic-cli"), "exit 0")?;
        }
        let failure = launch_with(
            &fixture.agents,
            &fixture.context,
            &fixture.payload.run_id,
            &fixture.payload,
            &fixture.tree.path("workspace"),
        )
        .await
        .expect_err("a provider without a program or a command must refuse");
        assert_eq!(failure.reason, ExitReason::PrepareFailed);
        assert!(failure.detail.contains(detail), "{}", failure.detail);
        assert!(
            !fixture
                .host
                .requests()
                .iter()
                .any(|request| request["method"] == "spawn")
        );
    }
    Ok(())
}

#[cfg(unix)]
async fn droid_launch_fixture(mode: DroidMode, resume: Option<&str>) -> Result<LaunchFixture> {
    let mut fixture = LaunchFixture::new().await?;
    executable(&fixture.tree.path("bin").join("droid"), "exit 0")?;
    fixture.payload.provider = "droid".into();
    fixture.payload.droid_mode = mode;
    fixture.payload.resume_session_id = resume.map(str::to_owned);
    Ok(fixture)
}

#[cfg(unix)]
fn droid_settings_path(fixture: &LaunchFixture) -> PathBuf {
    fixture
        .tree
        .path("run_root")
        .join("assets/droid-settings.json")
}

#[cfg(unix)]
fn droid_settings_fixture(path: &Path) -> Result<()> {
    // Seed only the node-owned asset. The regular launch fixture drives the
    // shared host lifecycle while Droid admission remains closed.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().context("settings directory")?)?;
    fs::write(path, br#"{"hooks":{"hooksDisabled":false}}"#)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(unix)]
async fn check_droid_refusal(fixture: &LaunchFixture, detail: &str) -> Result<()> {
    let failure = launch_with(
        &fixture.agents,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.tree.path("workspace"),
    )
    .await
    .expect_err("unwitnessed Droid launch must refuse");
    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert_eq!(failure.detail, detail);
    assert!(!droid_settings_path(fixture).exists());
    assert!(
        !fixture
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn")
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn droid_exec_refuses_while_prompt_transport_is_unverified() -> Result<()> {
    let mut fixture = droid_launch_fixture(DroidMode::Exec, None).await?;
    fixture.set_private_prompt();
    check_droid_refusal(&fixture, "droid_exec_stdin_unverified").await
}

#[cfg(unix)]
#[tokio::test]
async fn droid_exec_with_empty_private_prompt_still_refuses() -> Result<()> {
    let mut fixture = droid_launch_fixture(DroidMode::Exec, None).await?;
    fixture.payload.prompt_transport = Some(PromptTransport::PrivateV1);
    fixture.payload.prompt.clear();
    check_droid_refusal(&fixture, "droid_exec_stdin_unverified").await
}

#[cfg(unix)]
#[tokio::test]
async fn droid_interactive_refuses_before_contacting_terminal_host() -> Result<()> {
    for (resume, prompt) in [
        (None, ""),
        (None, "synthetic initial prompt"),
        (Some("fixture-resume"), ""),
        (Some("fixture-resume"), "synthetic follow-up prompt"),
    ] {
        for transport in [None, Some(PromptTransport::PrivateV1)] {
            let mut fixture = droid_launch_fixture(DroidMode::Interactive, resume).await?;
            fixture.payload.prompt = prompt.into();
            fixture.payload.prompt_transport = transport;
            check_droid_refusal(&fixture, "droid_interactive_settings_unverified").await?;
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn droid_refused_commit_removes_settings_after_aborting_child() -> Result<()> {
    let fixture = LaunchFixture::new().await?;
    let path = droid_settings_path(&fixture);
    droid_settings_fixture(&path)?;
    fixture.host.reject_next_commit();
    let failure = launch_with(
        &fixture.agents,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.tree.path("workspace"),
    )
    .await
    .expect_err("fake host refused commit");
    assert_eq!(failure.reason, ExitReason::LaunchFailed);
    assert!(
        fixture
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn")
    );
    assert!(!path.exists(), "remove settings after the aborted start");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn droid_ambiguous_start_keeps_settings_until_exact_absence() -> Result<()> {
    let fixture = LaunchFixture::new().await?;
    let path = droid_settings_path(&fixture);
    droid_settings_fixture(&path)?;
    fixture.host.lose_next_commit_reply();
    let failure = launch_with(
        &fixture.agents,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.tree.path("workspace"),
    )
    .await
    .expect_err("fake host lost the commit reply and refused the retry");
    assert_eq!(failure.reason, ExitReason::LaunchFailed);
    assert!(path.exists(), "an ambiguous start must retain ownership");
    {
        let mut state = fixture.agents.state.lock().await;
        state.acknowledge_exit(&fixture.payload.run_id);
        state.commit(&fixture.agents.home, &fixture.agents.changed)?;
    }
    let reopened = NodeAgents::open(&fixture.agents.home)?;
    assert!(path.exists(), "report acknowledgement does not prove exit");
    reconcile(&reopened).await?;
    assert!(!path.exists(), "exact inventory absence permits cleanup");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn droid_lost_exit_event_retires_settings_on_reconcile() -> Result<()> {
    let fixture = LaunchFixture::new().await?;
    let path = droid_settings_path(&fixture);
    droid_settings_fixture(&path)?;
    fixture.launch().await?;
    fixture.host.clear_inventory();

    let reopened = NodeAgents::open(&fixture.agents.home)?;
    assert!(
        path.exists(),
        "startup keeps an owned artifact before inventory"
    );
    reconcile(&reopened).await?;
    assert!(!path.exists(), "inventory recovers the missing exit event");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn droid_startup_sweep_removes_orphan_settings_and_preserves_owned_settings() -> Result<()> {
    let fixture = LaunchFixture::new().await?;
    let owned = droid_settings_path(&fixture);
    droid_settings_fixture(&owned)?;
    fixture.launch().await?;
    let orphan = fixture
        .agents
        .home
        .join("run/sandbox/orphan-run_01/assets/droid-settings.json");
    droid_settings_fixture(&orphan)?;

    NodeAgents::open(&fixture.agents.home)?;

    assert!(!orphan.exists(), "startup sweeps unowned runtime settings");
    assert!(owned.is_file(), "startup keeps settings owned by a run");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn launch_keeps_the_prompt_out_of_spawn_requests_and_durable_state() -> Result<()> {
    let mut fixture = LaunchFixture::build_case(false, "grok-agent").await?;
    fixture.set_private_prompt();
    fixture.launch().await?;

    let requests = fixture.host.requests();
    let spawn = requests
        .iter()
        .find(|request| request["method"] == "spawn")
        .context("spawn request")?;
    let state_path = fixture.agents.home.join("node/agents.json");
    let state = fs::read_to_string(state_path)?;
    assert!(
        !contains_private_prompt(&state),
        "the node persisted prompt bytes in the run record"
    );
    assert!(
        !contains_private_prompt(&serde_json::to_string(spawn)?),
        "the node included prompt bytes in the terminal spawn request"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_agent_launch_supplies_a_private_prompt_file() -> Result<()> {
    let (removed, resume) = grok_private_prompt_launch("grok-agent", GrokEnd::Exit).await?;
    assert!(resume.is_none(), "a fresh launch has no resume selector");
    assert!(removed, "terminal exit must remove the prompt file");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_resume_supplies_a_private_prompt_file_and_keeps_resume_identity() -> Result<()> {
    let expected = CommandCase::new("grok-resume")?
        .payload
        .resume_session_id
        .context("fixture resume identity")?;
    let (removed, resume) = grok_private_prompt_launch("grok-resume", GrokEnd::Exit).await?;
    assert_eq!(resume.as_deref(), Some(expected.as_str()));
    assert!(removed, "terminal exit must remove the prompt file");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_prompt_file_is_removed_on_failed_launch() -> Result<()> {
    let (removed, _) = grok_private_prompt_launch("grok-agent", GrokEnd::CommitRefused).await?;
    assert!(removed, "a refused commit must remove the prompt file");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_prompt_file_is_removed_on_restart_after_the_child_disappears() -> Result<()> {
    let (removed, _) = grok_private_prompt_launch("grok-agent", GrokEnd::Restart).await?;
    assert!(removed, "restart must remove the orphan prompt file");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_prompt_file_is_removed_even_when_the_run_root_is_kept() -> Result<()> {
    let (removed, _) = grok_private_prompt_launch("grok-agent", GrokEnd::DiagnosticsKept).await?;
    assert!(removed, "retained diagnostics must omit the prompt");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_prompt_file_survives_an_uncertain_commit_until_reconciliation() -> Result<()> {
    let (removed, _) = grok_private_prompt_launch("grok-agent", GrokEnd::CommitUncertain).await?;
    assert!(
        removed,
        "reconciliation must remove the prompt after the missing child is confirmed"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn startup_removes_an_orphan_prompt_and_preserves_a_live_grok_prompt() -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    const ORPHAN_RUN: &str = "2b1c6a79-781c-4e2e-8edf-101925f27112";
    const NON_UUID_RUN: &str = "interrupted_run-9";
    let mut fixture = LaunchFixture::build_case(false, "grok-agent").await?;
    fixture.set_private_prompt();
    fixture.launch().await?;
    let live_root = fixture.tree.path("run_root");
    let live_prompt = live_root.join("assets/prompt.md");
    let orphan_dir = live_root.with_file_name(ORPHAN_RUN).join("assets");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&orphan_dir)?;
    let orphan = orphan_dir.join("prompt.md");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&orphan)?;
    std::io::Write::write_all(&mut file, fixture.payload.prompt.as_bytes())?;
    drop(file);
    let stdin_dir = fixture.agents.home.join("node/prompts");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&stdin_dir)?;
    let stdin_orphan = stdin_dir.join(format!("{NON_UUID_RUN}.stdin"));
    fs::copy(&orphan, &stdin_orphan)?;

    let state = persisted_state(&fixture.agents.home)?;
    assert!(!state.runs.contains_key(ORPHAN_RUN));
    assert!(!state.runs.contains_key(NON_UUID_RUN));
    assert_eq!(
        state.runs[&fixture.payload.run_id].phase,
        RunPhase::Launched
    );
    assert!(orphan.try_exists()?);
    let reopened = NodeAgents::open(&fixture.agents.home)?;
    reconcile(&reopened).await?;

    assert!(
        fs::read(&live_prompt)? == fixture.payload.prompt.as_bytes(),
        "startup must keep the live child's prompt"
    );
    assert!(
        !orphan.try_exists()?,
        "startup must remove the prompt left before its run was persisted"
    );
    assert!(
        !stdin_orphan.try_exists()?,
        "startup must remove private stdin for an accepted non-UUID run ID"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn startup_preserves_the_prompt_of_an_uncertain_grok_run_with_a_live_child() -> Result<()> {
    let mut fixture = LaunchFixture::build_case(false, "grok-agent").await?;
    fixture.set_private_prompt();
    fixture.host.lose_next_commit_reply();
    assert!(fixture.launch().await.is_err(), "the commit reply was lost");
    let state = persisted_state(&fixture.agents.home)?;
    let run = &fixture.payload.run_id;
    assert!(state.runs[run].prompt_exit_pending);
    {
        let mut state = fixture.agents.state.lock().await;
        state.exits.retain(|report| &report.exit.run_id != run);
        state.acknowledge_exit(run);
        assert!(state.runs[run].prompt_exit_pending);
        state.commit(&fixture.agents.home, &fixture.agents.changed)?;
    }
    let prompt = fixture.tree.path("run_root").join("assets/prompt.md");
    fixture
        .host
        .set_inventory(vec![json!({"terminal_id": fixture.payload.terminal_id})]);
    let reopened = NodeAgents::open(&fixture.agents.home)?;
    reconcile(&reopened).await?;

    assert!(
        fs::read(&prompt)? == fixture.payload.prompt.as_bytes(),
        "startup must keep the prompt while the child may still read it"
    );
    fixture
        .host
        .set_inventory(vec![json!({"terminal_id": null})]);
    reconcile(&reopened).await?;
    assert!(prompt.try_exists()?);
    fixture.host.clear_inventory();
    reconcile(&reopened).await?;
    assert!(!prompt.try_exists()?);
    assert!(!persisted_state(&reopened.home)?.runs.contains_key(run));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn startup_prompt_sweep_does_not_follow_a_run_or_assets_directory_link() -> Result<()> {
    use std::os::unix::fs::symlink;

    let fixture = LaunchFixture::build_case(false, "grok-agent").await?;
    let managed = fixture.tree.path("run_root");
    let workspace = fixture.tree.path("workspace");
    let external_run = workspace.join("external-run");
    let external_assets = workspace.join("external-assets");
    fs::create_dir_all(external_run.join("assets"))?;
    fs::create_dir_all(&external_assets)?;
    let via_run_link = external_run.join("assets/prompt.md");
    let via_assets_link = external_assets.join("prompt.md");
    fs::write(&via_run_link, b"outside through run")?;
    fs::write(&via_assets_link, b"outside through assets")?;
    let linked_run = managed.with_file_name("0d9be383-f6e9-497e-8164-9bc921ebe559");
    let linked_assets = managed.with_file_name("ca92c19f-20a1-4f9d-a5eb-89101d175f75");
    fs::create_dir_all(&linked_assets)?;
    symlink(external_run, linked_run)?;
    symlink(external_assets, linked_assets.join("assets"))?;

    let reopened = NodeAgents::open(&fixture.agents.home)?;
    reconcile(&reopened).await?;

    assert_eq!(fs::read(via_run_link)?, b"outside through run");
    assert_eq!(fs::read(via_assets_link)?, b"outside through assets");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_refuses_spawn_if_the_sandbox_prompt_disappears() -> Result<()> {
    let mut fixture = LaunchFixture::build_case(true, "grok-agent").await?;
    fixture.set_private_prompt();
    let (entered, release) = fixture.policy.as_ref().context("preflight barrier")?;
    let prompt = fixture.tree.path("run_root").join("assets/prompt.md");
    let remove_during_preflight = async {
        let removal = tokio::time::timeout(Duration::from_secs(45), async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            while !entered.try_exists()? {
                poll.tick().await;
            }
            fs::remove_file(&prompt)
        })
        .await;
        fs::write(release, [])?;
        removal.context("waiting for sandbox preflight")??;
        Ok::<_, anyhow::Error>(())
    };
    let (launched, removed) = tokio::join!(fixture.launch(), remove_during_preflight);
    removed?;
    let error = launched.expect_err("Grok must refuse to start without its prompt file");
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("grok_prompt_file_unavailable"));
    assert!(!contains_private_prompt(&diagnostic));
    assert!(
        !fixture
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn"),
        "terminal spawn must not receive an unreadable prompt path"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_exit_cleanup_preserves_a_prompt_symlink_target_outside_the_run() -> Result<()> {
    let mut fixture = LaunchFixture::build_case(false, "grok-agent").await?;
    fixture.set_private_prompt();
    fixture.launch().await?;
    let prompt = fixture.tree.path("run_root").join("assets/prompt.md");
    let external = fixture.tree.path("workspace").join("outside-prompt.md");
    fs::write(&external, b"unrelated fixture data")?;
    fs::remove_file(&prompt)?;
    std::os::unix::fs::symlink(&external, &prompt)?;

    record_grok_terminal_exit(&fixture).await?;

    assert_eq!(fs::read(&external)?, b"unrelated fixture data");
    let state = persisted_state(&fixture.agents.home)?;
    assert_eq!(state.runs[&fixture.payload.run_id].phase, RunPhase::Exited);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn grok_prompt_cleanup_failure_logs_a_fixed_reason_and_settles_the_exit() -> Result<()> {
    let mut fixture = LaunchFixture::build_case(false, "grok-agent").await?;
    fixture.set_private_prompt();
    fixture.launch().await?;
    let prompt = fixture.tree.path("run_root").join("assets/prompt.md");
    fs::remove_file(&prompt)?;
    fs::create_dir(&prompt)?;
    fs::write(prompt.join("keep"), b"directory contents")?;
    fixture.host.clear_inventory();

    let trace = fixture.tree.path("gobby_home").join("prompt-cleanup.log");
    let log_output = fs::File::create(&trace)?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || log_output.try_clone().expect("clone fixture log writer"))
        .finish();
    let reopened = NodeAgents::open(&fixture.agents.home)?;
    {
        let _subscriber = tracing::subscriber::set_default(subscriber);
        reconcile(&reopened).await?;
    }

    let state = persisted_state(&fixture.agents.home)?;
    assert_eq!(state.runs[&fixture.payload.run_id].phase, RunPhase::Exited);
    assert!(prompt.join("keep").try_exists()?);
    let diagnostic = fs::read_to_string(trace)?;
    assert!(diagnostic.contains("grok_prompt_file_cleanup_failed"));
    assert!(!contains_private_prompt(&diagnostic));
    assert!(!diagnostic.contains(prompt.to_string_lossy().as_ref()));
    Ok(())
}

#[cfg(unix)]
enum GrokEnd {
    Exit,
    CommitRefused,
    CommitUncertain,
    DiagnosticsKept,
    Restart,
}

#[cfg(unix)]
async fn grok_private_prompt_launch(case: &str, end: GrokEnd) -> Result<(bool, Option<String>)> {
    use std::os::unix::fs::PermissionsExt;

    let mut fixture = LaunchFixture::build_case(false, case).await?;
    fixture.set_private_prompt();
    match end {
        GrokEnd::CommitRefused => fixture.host.reject_next_commit(),
        GrokEnd::CommitUncertain => fixture.host.lose_next_commit_reply(),
        _ => {}
    }
    fixture.host.hold_next_reply("spawn");
    let observe = async {
        let held = tokio::time::timeout(
            Duration::from_secs(45),
            fixture.host.wait_for_held_reply("spawn"),
        )
        .await;
        let observed = (|| {
            held.context("waiting for the terminal spawn request")?;
            let requests = fixture.host.requests();
            let spawn = requests
                .iter()
                .find(|request| request["method"] == "spawn")
                .context("spawn request")?;
            let argv = spawn["argv"].as_array().context("spawn arguments")?;
            let file = argv
                .windows(2)
                .find(|pair| pair[0] == "--prompt-file")
                .and_then(|pair| pair[1].as_str())
                .context("Grok must receive a private prompt-file path")?;
            let path = Path::new(file).to_path_buf();
            let directory = path.parent().context("prompt directory")?;
            let modes = (
                fs::metadata(&path)?.permissions().mode() & 0o777,
                fs::metadata(directory)?.permissions().mode() & 0o777,
            );
            let exact_bytes = fs::read(&path)? == fixture.payload.prompt.as_bytes();
            let exposed = contains_private_prompt(&serde_json::to_string(spawn)?);
            let resume = argv
                .windows(2)
                .find(|pair| pair[0] == "--resume")
                .and_then(|pair| pair[1].as_str())
                .map(str::to_owned);
            Ok::<_, anyhow::Error>((path, modes, exact_bytes, exposed, resume))
        })();
        fixture.host.release_held_reply("spawn");
        observed
    };
    let (launched, observed) = tokio::join!(fixture.launch(), observe);
    let (path, modes, exact_bytes, exposed, resume) = observed?;
    assert_eq!(modes, (0o600, 0o700));
    assert!(
        exact_bytes,
        "the prompt file must contain both lines exactly"
    );
    assert!(
        !exposed,
        "spawn arguments and environment must omit prompt bytes"
    );
    assert!(path.is_absolute() && !path.starts_with(fixture.tree.path("workspace")));
    assert_eq!(
        path,
        fixture.tree.path("run_root").join("assets/prompt.md"),
        "Grok should use the existing sandbox copy"
    );
    assert_ne!(
        path,
        fixture
            .agents
            .home
            .join(format!("node/prompts/{SRT_RUN_ID}.md")),
        "the provider file must be separate from the sandbox input file"
    );
    if matches!(end, GrokEnd::CommitRefused) {
        assert!(launched.is_err(), "the test host refused the commit");
        assert!(
            fixture
                .host
                .requests()
                .iter()
                .any(|r| r["method"] == "kill")
        );
        return Ok((!path.try_exists()?, resume));
    }

    if matches!(end, GrokEnd::CommitUncertain) {
        assert!(launched.is_err(), "the commit result was lost");
        assert_eq!(
            fixture
                .host
                .requests()
                .iter()
                .filter(|r| r["method"] == "spawn_commit")
                .count(),
            2,
            "the host did not accept the retry"
        );
    } else {
        launched?;
    }
    // A spawn acknowledgement can arrive before the provider opens its prompt file.
    // Model that late open through the exact path handed to the terminal host.
    assert!(
        fs::read(&path)? == fixture.payload.prompt.as_bytes(),
        "the prompt remains readable with exact bytes after launch returns"
    );
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    match end {
        GrokEnd::Exit => record_grok_terminal_exit(&fixture).await?,
        GrokEnd::DiagnosticsKept => {
            record_grok_terminal_exit(&fixture).await?;
            assert_grok_diagnostics_kept(&fixture)?;
        }
        GrokEnd::Restart | GrokEnd::CommitUncertain => {
            fixture.host.clear_inventory();
            let reopened = NodeAgents::open(&fixture.agents.home)?;
            reconcile(&reopened).await?;
        }
        GrokEnd::CommitRefused => unreachable!("refused commits return before reading the file"),
    }
    let state = persisted_state(&fixture.agents.home)?;
    assert_eq!(state.runs[&fixture.payload.run_id].phase, RunPhase::Exited);
    Ok((!path.try_exists()?, resume))
}

#[cfg(unix)]
fn assert_grok_diagnostics_kept(fixture: &LaunchFixture) -> Result<()> {
    use gobby_daemon::nodes::agents::sandbox::reaper::SandboxReaper;

    let violations = fixture.tree.path("run_root").join("logs/violations.jsonl");
    fs::write(&violations, "{}\n")?;
    let log_root = fixture.agents.home.join("logs");
    fs::create_dir_all(&log_root)?;
    // A file at the retention directory makes the reaper preserve the run root.
    fs::write(log_root.join("sandbox-violations"), "fixture blocker")?;
    let reaper = SandboxReaper::new(fixture.agents.home.clone(), &BTreeMap::new());
    let result = reaper.reap_roots(&fixture.payload.run_id)?;
    assert_eq!(result.skipped_roots, 1);
    assert!(violations.exists(), "the diagnostics root was retained");
    Ok(())
}

#[cfg(unix)]
async fn record_grok_terminal_exit(fixture: &LaunchFixture) -> Result<()> {
    let observe = async {
        fixture.host.wait_for_requests("list", 1).await;
        let host_terminal_id = fixture.agents.state.lock().await.runs[&fixture.payload.run_id]
            .host_terminal_id
            .clone()
            .context("the launch recorded its host terminal")?;
        fixture
            .host
            .terminal_exited_for(&fixture.payload.terminal_id, &host_terminal_id)?;
        loop {
            let changed = fixture.agents.changed.notified();
            let exited = fixture.agents.state.lock().await.runs[&fixture.payload.run_id].phase
                == RunPhase::Exited;
            if exited {
                return Ok(());
            }
            changed.await;
        }
    };
    tokio::select! {
        result = watch_exits(&fixture.agents) => {
            result?;
            anyhow::bail!("exit watcher stopped before settling the terminal");
        }
        result = tokio::time::timeout(Duration::from_secs(5), observe) => result?,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn launch_cancelled_during_preflight_removes_the_original_prompt() -> Result<()> {
    let fixture = LaunchFixture::build(true).await?;
    let (entered, release) = fixture.policy.as_ref().context("preflight barrier")?;
    let prompt = fixture
        .agents
        .home
        .join(format!("node/prompts/{}.md", fixture.payload.run_id));
    let cancel = async {
        let result = tokio::time::timeout(Duration::from_secs(45), async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            while !entered.try_exists()? {
                poll.tick().await;
            }
            let mode = file_mode(&prompt);
            fixture
                .agents
                .state
                .lock()
                .await
                .cancelled
                .insert(fixture.payload.run_id.clone(), u64::MAX);
            mode
        })
        .await;
        fs::write(release, [])?;
        result.context("waiting for sandbox preflight")?
    };

    let (launched, mode) = tokio::join!(fixture.launch(), cancel);

    assert!(!prompt.try_exists()?, "remove the cancelled prompt");
    assert_eq!(mode?, 0o600);
    let error = launched.expect_err("cancelled launch must refuse before host contact");
    assert!(error.to_string().contains("preparation cancelled"));
    assert!(
        !fixture
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn")
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn launch_removes_prompt_file() -> Result<()> {
    let fixture = LaunchFixture::new().await?;
    fixture.launch().await?;
    let prompts = fixture.agents.home.join("node/prompts");
    assert!(
        !prompts
            .join(format!("{}.md", fixture.payload.run_id))
            .exists()
    );
    assert_eq!(file_mode(&prompts)?, 0o700);
    assert_eq!(
        fs::read_to_string(fixture.agents.home.join("prompt-modes"))?,
        "700\n600\n"
    );
    let copied = fixture.tree.path("run_root").join("assets/prompt.md");
    assert_eq!(file_mode(&copied)?, 0o600);
    assert_eq!(fs::read_to_string(&copied)?, fixture.payload.prompt);
    let requests = fixture.host.requests();
    let spawn = requests
        .iter()
        .find(|r| r["method"] == "spawn")
        .context("spawn")?;
    assert_eq!(
        spawn["env"]["GOBBY_PROMPT_FILE"],
        copied.display().to_string()
    );

    let mut refused = LaunchFixture::new().await?;
    refused.payload.sandbox.enabled = false;
    assert!(refused.launch().await.is_err());
    assert!(
        !refused
            .agents
            .home
            .join(format!("node/prompts/{}.md", refused.payload.run_id))
            .exists()
    );
    assert!(
        !refused
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn")
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn launch_aborts_prepared_child_on_commit_failure() -> Result<()> {
    let fixture = LaunchFixture::new().await?;
    fixture.host.reject_next_commit();
    let failure = launch_with(
        &fixture.agents,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.tree.path("workspace"),
    )
    .await
    .expect_err("commit refused");
    assert_eq!(failure.reason, ExitReason::LaunchFailed);
    let requests = fixture.host.requests();
    let commit = requests
        .iter()
        .position(|r| r["method"] == "spawn_commit")
        .context("commit attempt")?;
    let abort = requests
        .iter()
        .position(|r| r["method"] == "kill")
        .context("prepared child must be aborted")?;
    assert!(commit < abort);
    assert_eq!(
        requests[abort]["host_terminal_id"],
        format!("host-{}", fixture.payload.terminal_id)
    );
    assert_eq!(requests[abort]["grace_ms"], 0);
    let state = persisted_state(&fixture.agents.home)?;
    assert!(!state.runs.contains_key(&fixture.payload.run_id));
    let exit = &state
        .exits
        .iter()
        .find(|record| record.exit.run_id == fixture.payload.run_id)
        .context("durable launch_failed exit missing")?
        .exit;
    assert_eq!(exit.reason, ExitReason::LaunchFailed);
    assert!(!exit.launched);
    assert_eq!(exit.terminal_id, fixture.payload.terminal_id);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn launch_trust_failure_only_warns() -> Result<()> {
    let fixture = LaunchFixture::new().await?;
    // Block the trust write while leaving the registered project readable by launch preflight.
    fs::write(fixture.context.home.join(".claude.json.lock"), [])?;
    fixture.launch().await?;
    assert!(
        fixture
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn_commit")
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn launch_seeds_provider_trust() -> Result<()> {
    for provider in ["claude", "codex"] {
        let mut fixture = LaunchFixture::new().await?;
        fixture.payload.provider = provider.into();
        fixture.payload.provider_args.clear();
        fixture.launch().await?;
        let cwd = fixture.tree.path("workspace");
        let key = cwd.to_str().context("workspace path")?;
        if provider == "claude" {
            let store: Value =
                serde_json::from_slice(&fs::read(fixture.context.home.join(".claude.json"))?)?;
            assert_eq!(store["projects"][key]["hasTrustDialogAccepted"], true);
        } else {
            let store: toml::Value = toml::from_str(&fs::read_to_string(
                fixture.context.home.join(".codex/config.toml"),
            )?)?;
            assert_eq!(
                store["projects"][key]["trust_level"].as_str(),
                Some("trusted")
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn codex_symlink_seed_is_refused_with_a_warning() -> Result<()> {
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "node_agents::launch_tests::codex_symlink_warning_child",
            "--ignored",
            "--nocapture",
        ])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        output.status.success(),
        "Codex warning child failed: {stderr}"
    );
    let warning = stderr
        .lines()
        .find(|line| line.starts_with("warning: codex trust seed failed:"))
        .context("Codex symlink refusal did not warn")?;
    assert!(
        warning.contains("config.toml"),
        "warning omits Codex config: {warning}"
    );
    assert!(
        warning.contains("must not be a symlink"),
        "warning omits refusal reason: {warning}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
// test-quality: allow UNCONDITIONAL_SKIP -- not a test: the child process that codex_symlink_seed_is_refused_with_a_warning runs with --ignored to capture the launch warning
#[ignore = "subprocess helper for capturing the launch trust warning"]
async fn codex_symlink_warning_child() -> Result<()> {
    // The trust warning is a record; with no subscriber it is dropped, and the parent
    // test reads it from this child's stderr.
    gobby_daemon::logging::install_pre_config();
    let mut fixture = LaunchFixture::new().await?;
    fixture.payload.provider = "codex".into();
    fixture.payload.provider_args.clear();
    let codex_home = fixture.context.home.join(".codex");
    fs::create_dir_all(&codex_home)?;
    let target = fixture.context.home.join("preserved-config.toml");
    let original = "model = \"preserved-model\"\n";
    fs::write(&target, original)?;
    let config = codex_home.join("config.toml");
    std::os::unix::fs::symlink(&target, &config)?;
    let refusal = seed_trust(
        "codex",
        &fixture.context.home,
        &fixture.tree.path("workspace"),
    )
    .expect_err("Codex symlink must be refused");
    assert!(format!("{refusal:#}").contains("must not be a symlink"));
    fixture.launch().await?;
    assert!(fs::symlink_metadata(&config)?.file_type().is_symlink());
    assert_eq!(fs::read_to_string(&target)?, original);
    assert_eq!(
        persisted_state(&fixture.agents.home)?.runs[&fixture.payload.run_id].phase,
        RunPhase::Launched
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn agy_gate_reprobes_binary_changed_during_probe() -> Result<()> {
    let root = tempfile::tempdir()?;
    let binary = root.path().join("agy");
    let replacement = root.path().join("new-agy");
    executable(&replacement, "echo 'Antigravity v1.1.18'")?;
    executable(
        &binary,
        &format!("/bin/mv '{}' \"$0\"; echo 'v1.1.17'", replacement.display()),
    )?;
    agy_support(&root.path().display().to_string(), root.path()).map_err(anyhow::Error::msg)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn agy_gate_probes_again_after_a_timeout() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().display().to_string();
    let ready = root.path().join("ready");
    executable(
        &root.path().join("agy"),
        &format!(
            "[ -e '{}' ] || exec sleep 30; echo 'Antigravity v1.1.18'",
            ready.display()
        ),
    )?;
    let reason = ensure_agy_support_within(&path, root.path(), Duration::ZERO)
        .expect_err("a timed-out probe must refuse");
    assert!(reason.contains("version none"), "{reason}");
    fs::write(&ready, "")?;
    agy_support(&path, root.path()).map_err(anyhow::Error::msg)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn agy_gate_probes_again_after_output_held_past_the_exit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().display().to_string();
    let ready = root.path().join("ready");
    // The holder keeps stdout open until `root` is dropped and takes this script with it.
    executable(
        &root.path().join("agy"),
        &format!(
            "hold() {{ for _ in $(seq 300); do [ -e \"$0\" ] || exit 0; sleep 0.1; done; }}\n\
             [ -e '{}' ] || {{ hold & exit 0; }}\n\
             echo 'Antigravity v1.1.18'",
            ready.display()
        ),
    )?;
    let reason = agy_support(&path, root.path()).expect_err("held output must refuse");
    assert!(reason.contains("version none"), "{reason}");
    fs::write(&ready, "")?;
    agy_support(&path, root.path()).map_err(anyhow::Error::msg)?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn agy_refusal_is_prepare_failed() -> Result<()> {
    let mut fixture = LaunchFixture::new().await?;
    fixture.payload.provider = "agy".into();
    executable(&fixture.tree.path("bin").join("agy"), "echo 'agy v1.1.17'")?;
    let failure = launch_with(
        &fixture.agents,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &fixture.tree.path("workspace"),
    )
    .await
    .expect_err("old agy");
    assert_eq!(failure.reason, ExitReason::PrepareFailed);
    assert!(failure.detail.contains("1.1.18"));
    assert!(
        !fixture
            .host
            .requests()
            .iter()
            .any(|r| r["method"] == "spawn")
    );
    let state = persisted_state(&fixture.agents.home)?;
    assert!(
        !state.runs.contains_key(&fixture.payload.run_id),
        "refused AGY launch left its owner active"
    );
    let exit = &state
        .exits
        .iter()
        .find(|record| record.exit.run_id == fixture.payload.run_id)
        .context("durable prepare_failed exit missing")?
        .exit;
    assert_eq!(exit.reason, ExitReason::PrepareFailed);
    assert!(!exit.launched);
    assert_eq!(exit.terminal_id, fixture.payload.terminal_id);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn reconcile_after_restart() -> Result<()> {
    for epoch in [fake_gterm::EPOCH, "previous-host-epoch"] {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let agents = NodeAgents::open(home)?;
        {
            let mut state = agents.state.lock().await;
            state.host_epoch_id = Some(epoch.into());
            for id in ["present", "missing"] {
                let mut record = run(RunPhase::Launched, Some(workspace(home, false)));
                record.terminal_id = id.into();
                record.host_terminal_id = Some(format!("host-{id}"));
                state.runs.insert(id.into(), record);
            }
            state.commit(home, &agents.changed)?;
        }
        drop(agents);
        let agents = NodeAgents::open(home)?;
        let _host = fake_gterm::FakeGterm::start_with_inventory(
            home,
            vec![json!({
                "terminal_id":"present", "host_terminal_id":"host-present", "spawn_key":"present"
            })],
        )
        .await?;
        reconcile(&agents).await?;
        let state = persisted_state(home)?;
        assert!(
            state.runs.contains_key("present"),
            "epoch {epoch}: live pane was lost"
        );
        assert_eq!(
            state.runs.get("missing").map(|run| run.phase),
            Some(RunPhase::Exited),
            "epoch {epoch}: launched exit keeps its record until a report acknowledges it"
        );
        let exit = &state
            .exits
            .iter()
            .find(|exit| exit.exit.run_id == "missing")
            .context("missing exit")?
            .exit;
        assert_eq!(exit.reason, ExitReason::Exited);
        assert_eq!(exit.exit_code, None);
        assert!(exit.launched);
        assert!(exit.workspace.is_some());
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn exit_before_commit_reply_is_settled_for_owner() -> Result<()> {
    // The second subscribe_events lands after prepare_launch: git rev-parse,
    // policy compile, the ps shim, codesign, the monitor, and settings. The
    // test finished in 11.2 s at 1-minute load about 39, then in 12.2 s. At load 43 the 30 s
    // guard expired and the test wall was 33.4 s. 45 s is 15 s over that.
    // Each wait wakes on the host recording a request, so nothing polls.
    let prepare_guard = Duration::from_secs(45);
    let fixture = LaunchFixture::new().await?;
    let mut watcher = tokio::spawn({
        let agents = Arc::clone(&fixture.agents);
        async move { watch_exits(&agents).await }
    });
    tokio::time::timeout(prepare_guard, fixture.host.wait_for_requests("list", 1))
        .await
        .context("exit watcher did not finish its initial subscription/inventory request")?;
    // Serialize behind the watcher's initial inventory request before spawning.
    fixture
        .agents
        .host
        .call(|client| Box::pin(async move { client.list().await }))
        .await?;
    fixture.host.exit_before_next_commit_reply();
    let mut launch = Box::pin(fixture.launch());
    let consumed = fixture.host.wait_for_requests("subscribe_events", 2);
    let barrier = tokio::select! {
        result = &mut launch => anyhow::bail!("commit reply gate was bypassed: {result:?}"),
        result = &mut watcher => anyhow::bail!("exit watcher stopped: {result:?}"),
        result = tokio::time::timeout(prepare_guard, consumed) => result,
    };
    // The fake host closes the event stream only after sending the exit. A second
    // subscription proves the watcher consumed that stream before launch resumes.
    // Stop before reconnect reconciliation can conceal the discarded event.
    watcher.abort();
    let _ = watcher.await;
    fixture.host.release_commit_reply();
    barrier.with_context(|| {
        let methods: Vec<_> = fixture
            .host
            .requests()
            .iter()
            .map(|request| request["method"].clone())
            .collect();
        format!(
            "exit watcher did not reconnect while commit reply was gated; host methods: {methods:?}"
        )
    })?;
    launch.await?;
    let state = persisted_state(&fixture.agents.home)?;
    assert_eq!(
        state.runs.get(&fixture.payload.run_id).map(|run| run.phase),
        Some(RunPhase::Exited),
        "fast exit must settle its owner after launch completed successfully"
    );
    let exit = &state
        .exits
        .iter()
        .find(|record| record.exit.run_id == fixture.payload.run_id)
        .context("fast exit was not retained for its owner")?
        .exit;
    assert_eq!(exit.terminal_id, fixture.payload.terminal_id);
    assert_eq!(exit.reason, ExitReason::Exited);
    assert_eq!(exit.exit_code, Some(7));
    assert!(exit.launched);
    assert!(exit.workspace.is_some());
    let exits = serde_json::to_value(&state.exits)?;
    reconcile(&fixture.agents).await?;
    assert_eq!(
        serde_json::to_value(persisted_state(&fixture.agents.home)?.exits)?,
        exits
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn exit_events_record_exits() -> Result<()> {
    for cancelled in [false, true] {
        let root = tempfile::tempdir()?;
        let host = fake_gterm::FakeGterm::start_with_inventory(
            root.path(),
            vec![json!({
                "terminal_id":"fixture-terminal", "host_terminal_id":"fixture-host-terminal",
                "spawn_key":"run-exit"
            })],
        )
        .await?;
        let agents = Arc::new(NodeAgents::open(root.path())?);
        {
            let mut state = agents.state.lock().await;
            let mut record = run(RunPhase::Launched, Some(workspace(root.path(), false)));
            record.terminal_id = "fixture-terminal".into();
            record.host_terminal_id = Some("fixture-host-terminal".into());
            state.runs.insert("run-exit".into(), record);
            if cancelled {
                state.cancelled.insert("run-exit".into(), u64::MAX);
            }
            state.commit(root.path(), &agents.changed)?;
        }
        let mut watcher = tokio::spawn({
            let agents = Arc::clone(&agents);
            async move { watch_exits(&agents).await }
        });
        let ready = async {
            while !host
                .requests()
                .iter()
                .any(|r| r["method"] == "subscribe_events")
            {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            result = &mut watcher => { result??; anyhow::bail!("exit watcher stopped before subscribing"); }
            result = tokio::time::timeout(Duration::from_secs(5), ready) => { result?; }
        }
        // A subscriber exists before emission; durable state is the observable result.
        host.terminal_exited()?;
        let settled = async {
            loop {
                let changed = agents.changed.notified();
                if agents
                    .state
                    .lock()
                    .await
                    .runs
                    .get("run-exit")
                    .is_some_and(|run| run.phase == RunPhase::Exited)
                {
                    break;
                }
                changed.await;
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(5), settled).await;
        watcher.abort();
        result?;
        let state = persisted_state(root.path())?;
        let exit = &state
            .exits
            .iter()
            .find(|e| e.exit.run_id == "run-exit")
            .context("exit event not recorded")?
            .exit;
        assert_eq!(
            exit.reason,
            if cancelled {
                ExitReason::Cancelled
            } else {
                ExitReason::Exited
            }
        );
        assert_eq!(exit.exit_code, Some(0));
        assert!(exit.launched);
        assert!(exit.workspace.is_some());
    }
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_node_launch_is_unavailable_before_admission() -> anyhow::Result<()> {
    use anyhow::Context;
    use gobby_daemon::node_commands::{CONTRACT_VERSION, ErrReply, Stage};
    use gobby_daemon::nodes::agents::{
        NodeAgents,
        commands::{Admitted, admit},
        launch::LaunchContext,
        sandbox::runtime::SrtInstallation,
    };
    use serde_json::{Value, json};
    use std::{fs, path::PathBuf, sync::Arc, time::Duration};

    let root = tempfile::tempdir()?;
    let agents = Arc::new(NodeAgents::open(&root.path().join("node"))?);
    let home = root.path().join("home");
    let source = root.path().join("source");
    fs::create_dir(&source)?;
    let build = root.path().join("build");
    let context = Arc::new(LaunchContext {
        installation: SrtInstallation {
            root: PathBuf::new(),
            node: PathBuf::new(),
            runner: PathBuf::new(),
        },
        front_door_url: "http://127.0.0.1:0".into(),
        home: home.clone(),
        path_env: String::new(),
        ambient: Default::default(),
        cache_env: Default::default(),
        daemon_port: 0,
        websocket_port: 0,
        platform: "win32".into(),
    });
    let corpus: Value =
        serde_json::from_str(include_str!("../fixtures/node_commands/corpus.json"))?;
    let messages = corpus["messages"]
        .as_array()
        .context("command corpus messages")?;

    // Holding the state lock makes any attempted run lookup fail the deadline.
    let state = agents.state.lock().await;
    let before = state.clone();
    for command in ["agent.spawn", "agent.cancel", "terminal.write"] {
        let name = format!("command.{command}");
        let case = messages
            .iter()
            .find(|case| case["name"] == name)
            .context("command fixture")?;
        let mut frame: Value =
            serde_json::from_str(case["json"].as_str().context("command JSON")?)?;
        if command == "agent.spawn" {
            let payload = &mut frame["payload"];
            payload["source_root"] = json!(source);
            payload["build_root"] = json!(build);
            payload["sandbox"]["extra_read_paths"] = json!([]);
            payload["sandbox"]["extra_write_paths"] = json!([]);
            payload["sandbox"]["extra_deny_read_paths"] = json!([]);
            payload["sandbox"]["allow_network"] = json!(false);
        }
        let request_id = frame["request_id"]
            .as_str()
            .context("fixture request ID")?
            .to_owned();
        let mut malformed = frame.clone();
        malformed["payload"] = Value::Null;
        let mut wrong_version = malformed.clone();
        wrong_version["v"] = json!(CONTRACT_VERSION + 1);
        let mut unknown = malformed.clone();
        unknown["command"] = json!("node.unknown");

        for (frame, code) in [
            (frame, "unsupported_platform"),
            (malformed, "invalid_payload"),
            (wrong_version, "unsupported_version"),
            (unknown, "unknown_command"),
        ] {
            let reply = tokio::time::timeout(Duration::from_secs(1), async {
                let admitted = admit(&agents, &context, frame).await;
                assert!(
                    matches!(&admitted, Admitted::Answered(_)),
                    "{command}: admission retained work while expecting {code}"
                );
                admitted.run().await.reply
            })
            .await
            .with_context(|| format!("{command}: reply blocked while expecting {code}"))?;
            let reply: ErrReply = serde_json::from_value(reply)
                .with_context(|| format!("{command}: expected {code} error reply"))?;
            assert_eq!(reply.v, CONTRACT_VERSION, "{command}: {code}");
            assert_eq!(reply.request_id, request_id, "{command}: {code}");
            assert_eq!(reply.error.code, code, "{command}");
            assert_eq!(reply.error.stage, Some(Stage::None), "{command}: {code}");
        }
    }
    assert_eq!(*state, before);
    assert!(!home.try_exists()?, "admission created a provider home");
    assert!(!build.try_exists()?, "admission created a build root");
    assert!(
        fs::read_dir(&source)?.next().is_none(),
        "admission modified the source"
    );
    Ok(())
}
