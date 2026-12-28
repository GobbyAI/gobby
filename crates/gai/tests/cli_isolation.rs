//! Child isolation and cleanup for one-shot CLI text generation, against the shared synthetic
//! driver: complete argv, working directory, scoped environment and surviving processes.
//!
//! The process environment (a synthetic home, a sentinel agent token, a sentinel endpoint
//! credential and `CLAUDECODE`) comes from the `gai-cli-isolation-env` nextest setup script, so
//! the target runs only under nextest.
//! Nothing here prints argv or environment values: comparisons use `assert!` with fixed text.
#![cfg(unix)]
#![allow(dead_code, unused_imports)]

include!("cli_adapters/support.rs");

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::time::Instant;

use gobby_ai::llm::GenerationError;

/// A synthetic agent token the daemon process could hold; no child may inherit it.
const AGENT_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";
const SENTINEL: &str = "synthetic-agent-token-0001";
/// The variable that carries a Codex endpoint credential to its own child. A value the daemon
/// process inherits reaches no child (operator ruling "7. Strip"; Python passes it through at
/// _text_generation_adapters.py:190-193).
const ENDPOINT_KEY: &str = "GOBBY_CODEX_ENDPOINT_API_KEY";
const ENDPOINT_SENTINEL: &str = "synthetic-daemon-endpoint-value-0001";
/// What every child loses from the inherited environment.
const STRIPPED: [&str; 6] = [
    AGENT_TOKEN,
    ENDPOINT_KEY,
    "DATABASE_URL",
    "GCODE_DATABASE_URL",
    "GOBBY_POSTGRES_DSN",
    "GOBBY_DATABASE_URL",
];
/// Pinned claude-agent-sdk version (`uv.lock`), which the SDK writes into the child environment.
const SDK_VERSION: &str = "0.2.144";

/// The synthetic home, sentinel agent token and `CLAUDECODE` that the `gai-cli-isolation-env`
/// nextest setup script gives this process; returns the home's path.
fn isolated_process_env() -> String {
    assert!(
        std::env::var(AGENT_TOKEN).as_deref() == Ok(SENTINEL)
            && std::env::var(ENDPOINT_KEY).as_deref() == Ok(ENDPOINT_SENTINEL)
            && std::env::var("CLAUDECODE").as_deref() == Ok("1"),
        "run under nextest: the gai-cli-isolation-env setup script supplies the environment"
    );
    let home = std::env::var("HOME").expect("synthetic home");
    let name = Path::new(&home)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("");
    assert!(
        name.starts_with("gai-cli-home-"),
        "HOME is the setup script's synthetic home"
    );
    let mode = std::fs::metadata(&home)
        .expect("synthetic home")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700, "the synthetic home is owner-only");
    home
}

fn parent_env() -> BTreeMap<OsString, OsString> {
    std::env::vars_os().collect()
}

fn child_env(record: &Record) -> BTreeMap<OsString, OsString> {
    record.env.iter().cloned().collect()
}

fn with(
    mut env: BTreeMap<OsString, OsString>,
    add: &[(&str, &str)],
    remove: &[&str],
) -> BTreeMap<OsString, OsString> {
    for key in remove {
        env.remove(OsStr::new(key));
    }
    for (key, value) in add {
        env.insert((*key).into(), (*value).into());
    }
    env
}

/// Python `neutral_textgen_cwd` (src/gobby/llm/textgen_cwd.py:20-36): a fresh
/// `gobby-textgen-*` directory directly under the temp root. Returns the path as Python spells
/// it, `gettempdir()/<name>`.
fn neutral_cwd(record: &Record) -> String {
    let name = record
        .cwd
        .file_name()
        .and_then(|name| name.to_str())
        .expect("neutral cwd name");
    assert!(name.starts_with("gobby-textgen-"), "neutral cwd prefix");
    let root = std::env::temp_dir();
    assert!(
        record.cwd.parent() == Some(root.canonicalize().expect("temp root").as_path()),
        "neutral cwd sits directly under the temp root"
    );
    format!(
        "{}/{name}",
        root.to_str().expect("temp root").trim_end_matches('/')
    )
}

fn assert_argv(record: &Record, expected: &[&str], label: &str) {
    let actual: Vec<&str> = record
        .argv
        .iter()
        .skip(1)
        .map(|arg| arg.to_str().expect("UTF-8 argument"))
        .collect();
    assert!(
        actual == expected,
        "{label}: complete argv differs from Python"
    );
}

async fn generate_raw(
    fixture: &Fixture,
    provider: &str,
    model: &str,
    total: Option<f64>,
) -> Result<TextGenerationResult, GenerationError> {
    fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some(provider.into()),
            model: Some(model.into()),
            prompt: PROMPT.into(),
            total_timeout_seconds: total,
            ..Default::default()
        })
        .await
}

/// Whether `pid` names a live process; a zombie awaiting its reaper counts as gone, as in
/// gcore's child_tree tests. Each probe runs `ps`, which also paces the bounded wait below.
fn alive(pid: i32) -> bool {
    std::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|out| {
            out.status.success()
                && !String::from_utf8_lossy(&out.stdout)
                    .trim_start()
                    .starts_with('Z')
        })
}

#[tokio::test]
async fn runner_isolation_and_cleanup_match_python() {
    let _home = isolated_process_env();
    let fixture = Fixture::new("codex", "launch *\nignore-term\ngrandchild\nhang\n");
    let result = generate_raw(&fixture, "codex", "gpt-5", Some(1.0)).await;
    // Python: the outer budget cancels the call, and `_run_cli_text_generation_command`
    // (src/gobby/ai/_text_generation_adapters.py:177-227) cleans the process group up through
    // `_cleanup_cli_process` (:240-300): TERM to the group, then KILL after 2 s.
    assert!(
        matches!(&result, Err(GenerationError::Failed(message))
            if message == "Text generation exceeded total timeout (1s)"),
        "the hanging provider is cancelled by the total budget"
    );
    let record = Record::read(fixture.dir.path(), 1).expect("the provider was launched");
    let cwd = neutral_cwd(&record);
    let grandchild = record.grandchild.expect("the provider left a grandchild");
    let deadline = Instant::now() + Duration::from_secs(10);
    // Python awaits the group's cleanup before the cancelled call returns; allow only the
    // kernel's reaping of the killed group.
    while alive(grandchild) && Instant::now() < deadline {}
    assert!(
        !alive(grandchild),
        "no process of the provider's group survives cleanup"
    );
    assert!(
        !Path::new(&cwd).exists(),
        "the neutral cwd is removed with the call"
    );
    // Python: the inherited environment minus the agent token, with hooks disabled; the port
    // also strips an inherited endpoint credential.
    assert!(
        child_env(&record) == with(parent_env(), &[("GOBBY_HOOKS_DISABLED", "1")], &STRIPPED),
        "codex environment is the scoped parent environment"
    );
    assert!(
        record.env.iter().all(|(_, value)| value != SENTINEL),
        "the agent token value reaches no child variable"
    );
}

#[tokio::test]
async fn cli_argv_and_environment_match_python_with_native_claude_hook_guard() {
    let home = isolated_process_env();
    let scoped = |add: &[(&str, &str)]| {
        let mut add = add.to_vec();
        add.push(("GOBBY_HOOKS_DISABLED", "1"));
        with(parent_env(), &add, &STRIPPED)
    };
    let directive = composed_prompt();

    // Expected vectors come from each adapter's `build_command` under default config
    // (src/gobby/ai/_text_generation_builder.py:95-110; timeout 1200 s).
    let fixture = Fixture::new(
        "codex",
        "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("codex", "gpt-5", None).await;
    let record = fixture.record();
    let cwd = neutral_cwd(&record);
    let output = format!("{cwd}/last-message.txt");
    // Python: _text_generation_adapters.py:446-493.
    assert_argv(
        &record,
        &[
            "--ask-for-approval",
            "never",
            "exec",
            "--ephemeral",
            "--ignore-user-config",
            "--skip-git-repo-check",
            "--ignore-rules",
            "--sandbox",
            "read-only",
            "--output-last-message",
            &output,
            "--model",
            "gpt-5",
            "-",
        ],
        "codex",
    );
    assert!(child_env(&record) == scoped(&[]), "codex environment");

    let fixture = Fixture::new(
        "grok",
        "launch *\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("grok", "grok-4", None).await;
    let record = fixture.record();
    let cwd = neutral_cwd(&record);
    let socket = format!("{cwd}/leader.sock");
    let prompt_file = record.argv.last().expect("Grok prompt file");
    assert_eq!(
        Path::new(prompt_file).file_name(),
        Some(std::ffi::OsStr::new("prompt.txt"))
    );
    assert_argv(
        &record,
        &[
            "--output-format",
            "plain",
            "--permission-mode",
            "plan",
            "--max-turns",
            "1",
            "--no-memory",
            "--no-subagents",
            "--disable-web-search",
            "--deny",
            "*",
            "--disallowed-tools",
            "*",
            "--leader-socket",
            &socket,
            "--model",
            "grok-4",
            "--prompt-file",
            prompt_file.to_str().expect("temporary prompt file path"),
        ],
        "grok",
    );
    assert!(child_env(&record) == scoped(&[]), "grok environment");

    let fixture = Fixture::new("agy", include_str!("cli_adapters/agy_success.txt"));
    fixture.generate("agy", "gemini-3.7-flash", None).await;
    let record = fixture.record();
    neutral_cwd(&record);
    // The model still passes through unchanged (docs/port/record.md, debt:AI-1B).
    assert_argv(
        &record,
        &[
            "--sandbox",
            "--print-timeout",
            "1200s",
            "--model",
            "gemini-3.7-flash",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
        "agy",
    );
    assert!(child_env(&record) == scoped(&[]), "agy environment");
    let message: Value = serde_json::from_slice(record.stdin.as_deref().expect("AGY stdin"))
        .expect("AGY prompt message");
    assert!(message["message"]["content"].as_str() == Some(directive.as_str()));

    let fixture = Fixture::new(
        "droid",
        "launch *\nread-stdin\nstdout The synthetic fixture is ready.\nexit 0\n",
    );
    fixture.generate("droid", "claude-sonnet-4-6", None).await;
    let record = fixture.record();
    let cwd = neutral_cwd(&record);
    // The isolation environment remains rooted at `<cwd>/home`.
    assert_argv(
        &record,
        &[
            "exec",
            "--output-format",
            "text",
            "--model",
            "claude-sonnet-4-6",
        ],
        "droid",
    );
    let droid_home = format!("{cwd}/home");
    let config = format!("{droid_home}/.config");
    let data = format!("{droid_home}/.local/share");
    let state = format!("{droid_home}/.local/state");
    let cache = format!("{droid_home}/.cache");
    assert!(
        child_env(&record)
            == scoped(&[
                ("HOME", droid_home.as_str()),
                ("XDG_CONFIG_HOME", config.as_str()),
                ("XDG_DATA_HOME", data.as_str()),
                ("XDG_STATE_HOME", state.as_str()),
                ("XDG_CACHE_HOME", cache.as_str()),
            ]),
        "droid environment"
    );

    let fixture = Fixture::new(
        "claude",
        "launch *\nreply-json {\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$request_id\",\"response\":{}}}\nstdout {\"type\":\"result\",\"subtype\":\"success\",\"result\":\"The synthetic fixture is ready.\",\"usage\":{\"input_tokens\":3,\"output_tokens\":7}}\nread-stdin\nexit 0\n",
    );
    let result = generate_raw(&fixture, "claude", "claude-sonnet-4-6", None).await;
    assert!(result.is_ok(), "claude generation succeeds");
    let record = fixture.record();
    // Python: src/gobby/llm/claude_sdk.py:86-101 options, with the settings defaults
    // execute_sdk_query adds (src/gobby/llm/claude_runtime.py:22 and :179-182), rendered by the
    // pinned SDK's SubprocessCLITransport._build_command.
    let settings = format!("{home}/.gobby/settings/headless.json");
    assert_argv(
        &record,
        &[
            "--output-format",
            "stream-json",
            "--verbose",
            "--system-prompt",
            "You are a helpful assistant.",
            "--tools",
            "",
            "--max-turns",
            "8",
            "--model",
            "claude-sonnet-4-6",
            "--permission-mode",
            "default",
            "--settings",
            &settings,
            "--setting-sources=",
            "--input-format",
            "stream-json",
        ],
        "claude",
    );
    // Python: fixed_textgen_cwd (textgen_cwd.py:39-51) under the home directory.
    let claude_cwd = format!("{home}/.gobby/tmp/textgen");
    assert!(
        record.cwd == Path::new(&claude_cwd).canonicalize().expect("claude cwd"),
        "claude runs in the fixed textgen directory"
    );
    // The SDK environment (SubprocessCLITransport.connect): inherited minus CLAUDECODE, plus
    // its entrypoint, the textgen env (claude_sdk.py:50), its version and PWD. Python leaves
    // the agent token, an inherited endpoint credential and the database addresses in place here;
    // the port removes them from every child (plan, trust boundaries: scoped credentials never
    // leak to a child).
    // Native Claude also disables Gobby hooks when the headless settings file is absent.
    assert!(
        child_env(&record)
            == with(
                with(parent_env(), &[], &STRIPPED),
                &[
                    ("GOBBY_HOOKS_DISABLED", "1"),
                    ("CLAUDE_CODE_ENTRYPOINT", "sdk-py"),
                    ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
                    ("CLAUDE_AGENT_SDK_VERSION", SDK_VERSION),
                    ("PWD", claude_cwd.as_str()),
                ],
                &["CLAUDECODE"],
            ),
        "claude environment"
    );
}

/// A Responses-wire endpoint child carries its own configured credential under the key
/// variable, never the value the daemon process inherited.
#[tokio::test]
async fn endpoint_child_carries_its_own_credential_only() {
    isolated_process_env();
    const ENDPOINT: &str = "synthetic-strip-endpoint";
    const MODEL: &str = "synthetic-strip-model";
    const KEY: &str = "synthetic-strip-credential";
    let prefix = format!("ai.generation.endpoints.{ENDPOINT}");
    let fixture = Fixture::with_values(
        "codex",
        "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n",
        json!({
            (format!("{prefix}.api_base")): "https://synthetic-strip-endpoint.example.test/v1",
            (format!("{prefix}.wire_api")): "responses",
            (format!("{prefix}.model")): MODEL,
            (format!("{prefix}.api_key")): KEY,
        }),
    );
    let result = fixture
        .service
        .generate_result(TextGenerationRequest {
            provider: Some(format!("endpoint:{ENDPOINT}")),
            model: Some(MODEL.into()),
            prompt: PROMPT.into(),
            ..Default::default()
        })
        .await;
    assert!(
        result.is_ok_and(|result| result.text == ANSWER),
        "the endpoint generates through the Codex CLI"
    );
    let record = fixture.record();
    let values: Vec<&OsString> = record
        .env
        .iter()
        .filter(|(name, _)| name == ENDPOINT_KEY)
        .map(|(_, value)| value)
        .collect();
    assert!(
        values.len() == 1 && values[0] == KEY,
        "the key variable holds the endpoint's own credential"
    );
    assert!(
        record
            .env
            .iter()
            .all(|(_, value)| value != ENDPOINT_SENTINEL),
        "the inherited endpoint value reaches no child variable"
    );
    // Arguments are visible to every local user through the process table, so neither value
    // may appear in one, not even inside a `-c` override.
    assert!(
        record.argv.iter().all(|arg| {
            let arg = arg.to_string_lossy();
            !arg.contains(KEY) && !arg.contains(ENDPOINT_SENTINEL)
        }),
        "no child argument carries an endpoint credential"
    );
}

/// A provider credential the daemon process holds, which no isolation rule strips, so every
/// child inherits it. The `gai-cli-isolation-env` nextest setup script supplies it.
const INHERITED_KEY: &str = "SYNTHETIC_PROVIDER_API_KEY";
const INHERITED_SENTINEL: &str = "synthetic-inherited-provider-value-0001";
/// Ordinary child diagnostic text, no credential: it stays internal too.
const CHILD_DIAGNOSTIC: &str = "synthetic-child-diagnostic-marker";

/// A child that echoes an inherited credential on a failed exit, on stderr or on the stdout
/// fallback, yields a generation error that keeps its category, provider label, exit code and
/// Droid auth hint but carries neither the credential nor the child's own diagnostic text.
#[tokio::test]
async fn exit_message_never_carries_child_output_or_an_inherited_credential() {
    isolated_process_env();
    assert!(
        std::env::var(INHERITED_KEY).as_deref() == Ok(INHERITED_SENTINEL),
        "run under nextest: the gai-cli-isolation-env setup script supplies the inherited credential"
    );
    const HINT: &str = "Droid ran in an isolated temporary home; set FACTORY_API_KEY for headless \
                        auth without reusing your real Droid session state.";
    // The service reads the test process's FACTORY_API_KEY: the hint is due when it is absent
    // or empty.
    let hint_due = std::env::var_os("FACTORY_API_KEY").is_none_or(|key| key.is_empty());
    for stream in ["stderr", "stdout"] {
        let fixture = Fixture::new(
            "droid",
            &format!(
                "launch *\n{stream} Error: 401 Unauthorized {CHILD_DIAGNOSTIC} {INHERITED_SENTINEL}\nexit 3\n"
            ),
        );
        let result = generate_raw(&fixture, "droid", "claude-sonnet-4-6", None).await;
        let record = fixture.record();
        assert!(
            record
                .env
                .iter()
                .any(|(name, value)| name == INHERITED_KEY && value == INHERITED_SENTINEL),
            "{stream}: the child inherited the synthetic credential"
        );
        let Err(GenerationError::Failed(message)) = result else {
            panic!("{stream}: a failed exit is a Failed generation error");
        };
        assert!(
            message.starts_with("Droid exec failed with exit code 3"),
            "{stream}: the message keeps the Droid label and exit code"
        );
        assert!(
            message.ends_with(HINT) == hint_due,
            "{stream}: the Droid auth hint follows FACTORY_API_KEY"
        );
        assert!(
            !message.contains(INHERITED_SENTINEL),
            "{stream}: the message carries no inherited credential"
        );
        assert!(
            !message.contains(CHILD_DIAGNOSTIC),
            "{stream}: the message carries no child diagnostic text"
        );
    }
}
