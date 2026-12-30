use super::*;

#[test]
fn agy_argv_preserves_requested_terminal_lifetime() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/node_launch/corpus.json"
    ))?;
    let cases = corpus["cases"].as_array().context("the launch corpus")?;
    let case = cases
        .iter()
        .find(|case| case["name"] == "agy-fresh")
        .context("an AGY launch case")?;
    let mut payload: SpawnPayload = serde_json::from_value(case["inputs"]["payload"].clone())?;
    payload.prompt = "--literal prompt".into();
    payload.model = Some("gemini-2.5-flash".into());
    payload.reasoning_effort = Some("high".into());
    for (mode, prompt_flag) in [
        (None, "--print"),
        (Some("one_shot"), "--print"),
        (Some("unknown"), "--print"),
        (Some("interactive"), "--prompt-interactive"),
    ] {
        payload.execution_mode = mode.map(str::to_owned);
        assert_eq!(
            agy_argv(&payload, Path::new("/fixture/seat")),
            [
                "agy",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/fixture/seat",
                "--model",
                "gemini-2.5-flash",
                "--effort",
                "high",
                prompt_flag,
                "--literal prompt",
                "--sandbox=false",
            ],
            "{mode:?}"
        );
    }
    Ok(())
}

/// R7 of plan 27203 (PASS at RED, guard). A Codex seat Gobby launches, fresh or resumed, runs its
/// own app-server, so its hooks never come from a shared host. #27206 changes this on purpose.
#[test]
fn a_codex_seat_never_joins_a_shared_host() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/node_launch/corpus.json"
    ))?;
    let cases = corpus["cases"].as_array().context("the launch corpus")?;
    let sandbox = sandbox_fixture();
    for (name, resumed) in [("codex-fresh", false), ("codex-resume", true)] {
        let case = cases.iter().find(|case| case["name"] == name);
        let payload = &case.context("a Codex launch case")?["inputs"]["payload"];
        let payload: SpawnPayload = serde_json::from_value(payload.clone())?;
        let (cwd, home) = (Path::new("/fixture/seat"), Path::new("/fixture/home"));
        let argv = codex_argv(&payload, cwd, home, &sandbox, &BTreeMap::new());
        assert_eq!(argv[1] == "resume", resumed, "{name}");
        let flags = argv.iter().filter(|flag| *flag == "--no-daemon").count();
        assert_eq!(flags, 1, "{name}");
    }
    Ok(())
}

#[test]
fn marked_empty_prompts_do_not_create_composer_input_or_launch_arguments() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/node_launch/corpus.json"
    ))?;
    let cases = corpus["cases"].as_array().context("the launch corpus")?;
    assert!(!cases.is_empty(), "the launch corpus has test cases");
    let (cwd, home) = (Path::new("/fixture/seat"), Path::new("/fixture/home"));
    let sandbox = sandbox_fixture();
    let env = native_launch_fixture_env();
    for case in cases {
        let name = case["name"].as_str().context("a launch case name")?;
        let mut payload: SpawnPayload = serde_json::from_value(case["inputs"]["payload"].clone())?;
        payload.prompt.clear();
        payload.prompt_transport = Some(crate::node_commands::PromptTransport::PrivateV1);
        for mode in ["interactive", "one_shot"] {
            payload.execution_mode = Some(mode.into());
            assert!(
                !payload.has_private_composer_prompt(),
                "{name} {mode}: no empty composer write"
            );
            let argv = build_command(&payload, cwd, home, &sandbox, &env)?;
            assert!(
                !argv.iter().any(|arg| matches!(
                    arg.as_str(),
                    "" | "--prompt-file" | "--prompt-interactive" | "--print" | "--input-format"
                )),
                "{name} {mode}: no prompt argument"
            );
        }
    }
    Ok(())
}

fn native_launch_fixture_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("GOBBY_IS_SPAWNED_AGENT".into(), "1".into()),
        ("GOBBY_AGENT_RUN_ID".into(), "fixture-run".into()),
        ("GOBBY_SESSION_ID".into(), "fixture-session".into()),
        ("GOBBY_PROJECT_ID".into(), "fixture-project".into()),
    ])
}

#[test]
fn marked_claude_refuses_missing_or_empty_launch_identity_by_name() -> Result<()> {
    let mut payload = claude_fixture_payload()?;
    payload.prompt_transport = Some(crate::node_commands::PromptTransport::PrivateV1);
    let env = native_launch_fixture_env();
    let sandbox = sandbox_fixture();
    let (cwd, home) = (Path::new("/fixture/seat"), Path::new("/fixture/home"));
    let mut mismatches = Vec::new();
    for name in env.keys() {
        for incomplete in ["missing", "empty"] {
            let mut incomplete_env = env.clone();
            if incomplete == "missing" {
                incomplete_env.remove(name);
            } else {
                incomplete_env.insert(name.clone(), String::new());
            }
            let result = build_command(&payload, cwd, home, &sandbox, &incomplete_env);
            let expected = format!("Claude launch is missing {name}");
            if result
                .err()
                .is_none_or(|error| error.to_string() != expected)
            {
                mismatches.push((name, incomplete));
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "expected a names-only identity refusal for {mismatches:?}"
    );
    Ok(())
}

#[test]
fn unmarked_claude_preserves_split_and_equals_settings_argument_order() -> Result<()> {
    let mut payload = claude_fixture_payload()?;
    payload.prompt_transport = None;
    payload.prompt = "synthetic legacy prompt".into();
    payload.session_id = "fixture-claude-session".into();
    payload.model = None;
    payload.reasoning_effort = None;
    let sandbox = sandbox_fixture();
    let env = native_launch_fixture_env();
    let (cwd, home) = (Path::new("/fixture/seat"), Path::new("/fixture/home"));
    let caller = r#"{"theme":"dark","sandbox":{"enabled":true},"idleCompaction":true}"#;
    let equals = format!("--settings={caller}");
    let split_settings =
        json!({"theme":"dark","sandbox":{"enabled":false},"idleCompaction":false}).to_string();
    let equals_settings = json!({"sandbox":{"enabled":false},"idleCompaction":false}).to_string();
    let mut mismatches = Vec::new();
    for (name, args, tail) in [
        (
            "split",
            vec!["--verbose", "--settings", caller, "--debug"],
            vec![split_settings.as_str(), "--verbose", "--debug"],
        ),
        (
            "equals",
            vec!["--verbose", equals.as_str(), "--debug"],
            vec![
                equals_settings.as_str(),
                "--verbose",
                equals.as_str(),
                "--debug",
            ],
        ),
    ] {
        payload.provider_args = args.into_iter().map(str::to_owned).collect();
        let mut expected = vec![
            "claude",
            "--session-id",
            "fixture-claude-session",
            "--dangerously-skip-permissions",
            "--settings",
        ];
        expected.extend(tail);
        expected.push("synthetic legacy prompt");
        let actual = build_command(&payload, cwd, home, &sandbox, &env)?;
        if actual != expected {
            mismatches.push(name);
        }
    }
    assert!(
        mismatches.is_empty(),
        "legacy settings argv changed for {mismatches:?}"
    );
    Ok(())
}

fn claude_fixture_payload() -> Result<SpawnPayload> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/node_launch/corpus.json"
    ))?;
    let fixture = corpus["cases"]
        .as_array()
        .context("the launch corpus")?
        .iter()
        .find(|case| case["name"] == "claude-fresh")
        .context("fresh Claude launch case")?;
    serde_json::from_value(fixture["inputs"]["payload"].clone()).context("decode Claude payload")
}

#[test]
fn initial_and_resume_prompts_stay_out_of_native_launch_arguments() -> Result<()> {
    const SENTINEL: &str = "native-launch-prompt-fixture-marker";
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/node_launch/corpus.json"
    ))?;
    let cases = corpus["cases"].as_array().context("the launch corpus")?;
    assert!(!cases.is_empty(), "the launch corpus has test cases");
    let (cwd, home) = (Path::new("/fixture/seat"), Path::new("/fixture/home"));
    let sandbox = sandbox_fixture();
    let env = native_launch_fixture_env();
    let mut leaking = Vec::new();
    for case in cases {
        let name = case["name"].as_str().context("a launch case name")?;
        let mut payload: SpawnPayload = serde_json::from_value(case["inputs"]["payload"].clone())?;
        payload.prompt = format!("{SENTINEL}\nsecond line");
        payload.prompt_transport = Some(crate::node_commands::PromptTransport::PrivateV1);
        let argv = build_command(&payload, cwd, home, &sandbox, &env)?;
        if argv.iter().any(|argument| argument.contains(SENTINEL)) {
            leaking.push(name);
        }
    }
    assert!(
        leaking.is_empty(),
        "launch arguments exposed the prompt in {leaking:?}"
    );
    Ok(())
}

fn sandbox_fixture() -> SandboxLaunch {
    SandboxLaunch {
        node: "/fixture/node".into(),
        runner: "/fixture/runner".into(),
        settings: "/fixture/settings".into(),
        policy_hash: String::new(),
        violations: "/fixture/violations".into(),
        provider_executable: "/fixture/codex".into(),
        provider_args: vec![],
        env: BTreeMap::new(),
        read_paths: vec![],
        write_paths: vec![],
        deny_paths: vec![],
        run_socket_root: None,
    }
}

#[test]
fn quoted_escapes_non_ascii_and_del_like_json_dumps() {
    // json.dumps("é/\x7f"). Code point 92 is the backslash that begins each escape.
    let escape = char::from(92_u8);
    assert_eq!(
        quoted("é/\u{7f}"),
        format!("\"{escape}u00e9/{escape}u007f\"")
    );
    // json.dumps("plain") keeps ASCII as it is.
    assert_eq!(quoted("plain"), r#""plain""#);
}

#[test]
fn quoted_writes_an_astral_character_as_one_toml_scalar_escape() {
    // TOML 1.0 refuses the surrogate pair json.dumps writes for U+1F600, since a
    // surrogate is not a Unicode scalar value; its eight-digit escape is valid TOML.
    let escape = char::from(92_u8);
    assert_eq!(
        quoted("a\u{1f600}é"),
        format!("\"a{escape}U0001f600{escape}u00e9\"")
    );
}
