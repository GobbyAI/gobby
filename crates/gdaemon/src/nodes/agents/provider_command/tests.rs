use super::*;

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
fn initial_and_resume_prompts_stay_out_of_native_launch_arguments() -> Result<()> {
    const SENTINEL: &str = "native-launch-prompt-fixture-marker";
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/node_launch/corpus.json"
    ))?;
    let cases = corpus["cases"].as_array().context("the launch corpus")?;
    assert!(!cases.is_empty(), "the launch corpus has test cases");
    let (cwd, home) = (Path::new("/fixture/seat"), Path::new("/fixture/home"));
    let sandbox = sandbox_fixture();
    let env = BTreeMap::new();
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
