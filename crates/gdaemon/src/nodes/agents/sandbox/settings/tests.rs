//! Byte contract for `canonical_json`: Python's `json.dumps(sort_keys=True,
//! separators=(",", ":"))` escapes every character outside printable ASCII, so the
//! Rust settings bytes must match it for Unicode and non-BMP paths.

use super::canonical_json;
use serde_json::json;

#[test]
fn canonical_json_escapes_non_ascii_like_python() {
    let value = json!({
        "caf\u{e9}": "/tmp/caf\u{e9}",
        "k\u{1F600}": "/tmp/\u{1F600}\u{7f}\t\"\\"
    });

    // `\x5c` is a literal backslash, so the expected escape sequences stay ASCII.
    let expected = concat!(
        "{\"caf\x5cu00e9\":\"/tmp/caf\x5cu00e9\",",
        "\"k\x5cud83d\x5cude00\":\"/tmp/\x5cud83d\x5cude00\x5cu007f\\t\\\"\\\\\"}",
    );
    assert_eq!(canonical_json(&value), expected);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn rendered_agy_policy_admits_the_issuer_preflight() {
    use super::super::paths::{ResolvedPaths, canonical_paths, deny_paths, text};
    use super::render;
    use gobby_chat::hosts::launch::{PreparedAgyProbe, ProbeError, SandboxPolicy, SandboxSnapshot};
    use gobby_chat::ws_turn::TurnIdentity;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::Duration;

    let temp = tempfile::tempdir().expect("fixture home");
    let home = temp.path().canonicalize().expect("canonical home");
    let install = home.join("srt-install");
    let package = install.join("node_modules/@anthropic-ai/sandbox-runtime");
    fs::create_dir_all(&package).expect("fixture installation");
    fs::write(
        package.join("package.json"),
        r#"{"name":"@anthropic-ai/sandbox-runtime","version":"0.0.79"}"#,
    )
    .expect("fixture manifest");
    let runner = install.join("runner.mjs");
    fs::write(&runner, "// fixture runner\n").expect("fixture runner");
    let wrapper = home.join("node");
    let executable = home.join("agy");
    let hook = home.join("ghook");
    let script = b"#!/bin/sh\nprintf 'started\\n' > probe-ran\nprintf '0.0.0\\n'\n";
    for path in [&wrapper, &executable, &hook] {
        fs::write(path, script).expect("fixture executable");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("executable mode");
    }
    let registration = home.join("hooks.json");
    let command = format!("{} --cli agy --type PreToolUse", hook.display());
    let hooks = json!({"gobby": {"PreToolUse": [{
        "matcher": "*",
        "hooks": [{"type": "command", "command": command, "timeout": 45}],
    }]}});
    fs::write(&registration, hooks.to_string()).expect("fixture registration");
    let alias = home.join("registration-alias");
    symlink(&registration, &alias).expect("fixture alias");
    let config = home.join("srt.json");
    let rendered = render(
        &ResolvedPaths {
            provider: "agy".into(),
            write_paths: canonical_paths(
                [text(&home), text(&home.join("cache/absent"))],
                None,
                &home,
            ),
            deny_write_paths: deny_paths(
                [
                    &alias,
                    &home.join("missing-deny"),
                    &install,
                    &hook,
                    &wrapper,
                    &executable,
                    &config,
                ]
                .map(|path| text(path)),
                None,
                &home,
            ),
            ..ResolvedPaths::default()
        },
        &home,
    );
    let config_bytes = canonical_json(&rendered);
    fs::write(&config, &config_bytes).expect("rendered settings");
    let prepared = PreparedAgyProbe {
        target: TurnIdentity {
            session_id: "fixture-session".into(),
            project_id: "fixture-project".into(),
            conversation_id: "fixture-conversation".into(),
        },
        executable_hash: Sha256::digest(script).into(),
        sandbox_argv: vec![
            wrapper.into_os_string(),
            runner.into_os_string(),
            "--settings".into(),
            config.as_os_str().into(),
            "--violations".into(),
            home.join("violations").into_os_string(),
            "--".into(),
            executable.as_os_str().into(),
        ],
        executable,
        cwd: home.clone(),
        chat_environment: [("HOME".into(), home.as_os_str().into())].into(),
        slash_commands_enabled: true,
        hook_registration: registration,
        installed_ghook: hook,
        srt_config_hash: Sha256::digest(config_bytes.as_bytes()).into(),
        srt_config: config,
        sandbox: SandboxSnapshot {
            policy_hash: "fixture".into(),
            policy: SandboxPolicy::Enabled(rendered),
        },
        timeout: Duration::from_secs(5),
    };
    let result = crate::agy_activation::issue_chat_proof(prepared, 30.0).await;
    assert_eq!(result.err(), Some(ProbeError::UnsupportedVersion));
    assert_eq!(
        fs::read_to_string(home.join("probe-ran")).expect("fixture probe ran"),
        "started\n"
    );
}
