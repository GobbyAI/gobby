use super::*;

const CARGO: [&str; 4] = [
    "CARGO_INCREMENTAL",
    "RUSTC_WRAPPER",
    "SCCACHE_DIR",
    "SCCACHE_SERVER_UDS",
];

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

/// The argv prefix that removes `keys` at exec, in this order.
fn unsetting(keys: &[&str]) -> Vec<String> {
    let mut prefix = vec!["/usr/bin/env".to_owned()];
    for key in keys {
        prefix.extend(["-u".to_owned(), (*key).to_owned()]);
    }
    prefix.push("--".to_owned());
    prefix
}

/// Expected values follow `apply_native_env_policy` in `src/gobby/terminals/native_env_policy.py`.
#[test]
fn a_native_child_sees_only_what_its_cli_may_see() {
    let ambient = vars(&[
        ("CLAUDE_SECURESTORAGE_CONFIG_DIR", ""),
        ("GOOGLE_API_KEY", "daemon"),
        ("GOOGLE_APPLICATION_CREDENTIALS", "daemon"),
        ("HOME", "/daemon/home"),
        ("LANG", ""),
        ("PATH", "/daemon/bin"),
        ("SCCACHE_BUCKET", "daemon"),
        ("UNRELATED", "daemon"),
    ]);

    let agy = native_env_policy(
        "agy",
        vars(&[
            ("GEMINI_API_KEY", "launch"),
            ("NAME", "value"),
            ("PATH", "/launch/bin"),
            ("RUSTC_WRAPPER", "launch"),
            ("SCCACHE_ZONE", "launch"),
            ("VIRTUAL_ENV", "/launch/venv"),
        ]),
        &ambient,
    );
    let denied = [
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GOOGLE_APPLICATION_CREDENTIALS",
    ];
    let removed = [&denied[..], &CARGO, &["SCCACHE_BUCKET", "SCCACHE_ZONE"]].concat();
    assert_eq!(agy.argv_prefix, unsetting(&removed));
    assert_eq!(
        agy.env,
        vars(&[
            ("HOME", "/daemon/home"),
            ("NAME", "value"),
            ("PATH", "/launch/bin"),
            ("VIRTUAL_ENV", ""),
            ("VIRTUAL_ENV_PROMPT", ""),
        ])
    );

    let claude = native_env_policy("claude", BTreeMap::new(), &ambient);
    let removed = [&CARGO[..], &["SCCACHE_BUCKET"]].concat();
    assert_eq!(claude.argv_prefix, unsetting(&removed));
    assert_eq!(
        claude.env,
        vars(&[
            ("CLAUDE_SECURESTORAGE_CONFIG_DIR", ""),
            ("GOOGLE_APPLICATION_CREDENTIALS", "daemon"),
            ("HOME", "/daemon/home"),
            ("PATH", "/daemon/bin"),
            ("VIRTUAL_ENV", ""),
            ("VIRTUAL_ENV_PROMPT", ""),
        ])
    );
}

#[test]
fn a_managed_launch_never_inherits_an_older_agent_token() {
    let token = ("GOBBY_AGENT_API_TOKEN", "fixture");

    let managed = native_env_policy(
        "codex",
        vars(&[("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", "/fixture"), token]),
        &BTreeMap::new(),
    );
    let removed = [&CARGO[..], &["GOBBY_AGENT_API_TOKEN"]].concat();
    assert_eq!(managed.argv_prefix, unsetting(&removed));
    assert!(!managed.env.contains_key("GOBBY_AGENT_API_TOKEN"));

    let plain = native_env_policy(
        "codex",
        vars(&[("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", ""), token]),
        &BTreeMap::new(),
    );
    assert_eq!(plain.argv_prefix, unsetting(&CARGO));
    assert_eq!(plain.env["GOBBY_AGENT_API_TOKEN"], "fixture");
}

/// The node's terminal host hands a child its own environment, so the token must be unset at
/// exec even when the launch does not carry it.
#[cfg(unix)]
#[test]
fn a_managed_node_launch_never_inherits_an_older_agent_token() -> Result<()> {
    let corpus: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/node_launch/corpus.json"
    ))?;
    let case = corpus["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|case| case["name"] == "codex-fresh");
    let payload = serde_json::from_value(case.expect("a codex case")["inputs"]["payload"].clone())?;
    let launched = |sandbox_env: &[(&str, &str)]| {
        let sandbox_launch = SandboxLaunch {
            node: "/fixture/node".into(),
            runner: "/fixture/runner.mjs".into(),
            settings: "/fixture/settings.json".into(),
            policy_hash: "fixture".into(),
            violations: "/fixture/violations.jsonl".into(),
            provider_executable: "/fixture/codex".into(),
            provider_args: vec![],
            env: vars(sandbox_env),
            read_paths: vec![],
            write_paths: vec![],
            deny_paths: vec![],
            run_socket_root: None,
        };
        build_env(
            &payload,
            &EnvInputs {
                cwd: Path::new("/fixture"),
                gobby_home: Path::new("/fixture/home"),
                front_door_url: "http://127.0.0.1:1",
                prompt_file: Path::new("/fixture/prompt"),
                cache_env: &BTreeMap::new(),
                sandbox_launch: &sandbox_launch,
                ambient: &BTreeMap::new(),
            },
        )
    };

    let plain = launched(&[("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", "")])?;
    // The recorded case names its own server, so the other Codex key goes too.
    let removed = [&CARGO[..], &["CODEX_API_KEY"]].concat();
    assert_eq!(plain.argv_prefix, unsetting(&removed));

    let managed = launched(&[
        ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", "/fixture/bootstrap"),
        ("GOBBY_AGENT_API_TOKEN", "fixture"),
    ])?;
    let removed = [&removed[..], &["GOBBY_AGENT_API_TOKEN"]].concat();
    assert_eq!(managed.argv_prefix, unsetting(&removed));
    assert!(!managed.env.contains_key("GOBBY_AGENT_API_TOKEN"));
    Ok(())
}
