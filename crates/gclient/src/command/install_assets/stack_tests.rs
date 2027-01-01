//! Required service orchestration through a temporary fake gdaemon.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use super::install_required_stack;
use crate::command::operator_dispatch::OperatorContext;

#[tokio::test]
async fn policy_requires_healthy_stack() -> Result<(), Box<dyn std::error::Error>> {
    let refused: &[&str] = &["refusal"];
    let preflight: &[&str] = &["refusal", "postgres"];
    let all_services: &[&str] = &["refusal", "postgres", "qdrant", "falkordb"];
    let with_policy: &[&str] = &[
        "refusal",
        "postgres",
        "qdrant",
        "falkordb",
        "restart-policy:no",
    ];
    let with_policy_enabled: &[&str] = &[
        "refusal",
        "postgres",
        "qdrant",
        "falkordb",
        "restart-policy:unless-stopped",
    ];
    for (failure, expected, exit, restarts) in [
        ("refusal", refused, 1, false),
        ("postgres", preflight, 1, false),
        ("qdrant", all_services, 1, false),
        ("falkordb", all_services, 1, false),
        ("restart-policy:no", with_policy, 1, false),
        ("", with_policy, 0, false),
        ("", with_policy_enabled, 0, true),
    ] {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        let bin = home.join("bin");
        fs::create_dir(&bin)?;
        fs::write(home.join("fail"), failure)?;
        let daemon = bin.join("gdaemon");
        fs::write(
            &daemon,
            r#"#!/bin/sh
test "$1" = managed-services || exit 91
case "$2" in
    refusal) test "$3" = --install || exit 92; step=refusal ;;
    install)
        step="$3"
        test -f "$GOBBY_HOME/services/docker-compose.services.yml" || exit 94
        if test "$step" = postgres; then
            case "$*" in *--prepare-config-schema*) ;; *) exit 95 ;; esac
        fi
        ;;
    restart-policy) step="restart-policy:$3" ;;
    *) exit 93 ;;
esac
printf '%s\n' "$step" >> "$GOBBY_HOME/steps"
IFS= read -r fail < "$GOBBY_HOME/fail" || :
test "$step" != "$fail"
"#,
        )?;
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o700))?;
        let context = OperatorContext {
            cwd: home.clone(),
            gobby_home: home.clone(),
            config_path: None,
            bin_dir: bin,
            search_path: None,
            session: None,
            daemon_url: None,
            cargo_target_dir: None,
        };

        let output = install_required_stack(&context, restarts).await;
        assert_eq!(output.exit, exit, "failure={failure:?}");
        let steps = fs::read_to_string(home.join("steps"));
        let expected = format!("{}\n", expected.join("\n"));
        assert_eq!(
            steps.as_deref().ok(),
            Some(expected.as_str()),
            "failure={failure:?}, steps={steps:?}"
        );
    }
    Ok(())
}
