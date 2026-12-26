use std::fs;
use std::os::unix::fs::PermissionsExt;

use anyhow::Result;
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator_dispatch::{run, OperatorContext};

const POSTGRES_STATUS: &str = "cli_v1a_postgres_status";
const QDRANT_STATUS: &str = "cli_v1a_qdrant_status";
const REFUSED_INSTALLS: [&str; 2] = [
    "cli_v1a_postgres_install_refused",
    "cli_v1a_qdrant_install_refused",
];
const CASES: [&str; 12] = [
    "cli_v1a_postgres_help",
    "cli_v1a_postgres_unknown_subcommand",
    "cli_v1a_postgres_install_unknown_option",
    "cli_v1a_postgres_status_unknown_option",
    REFUSED_INSTALLS[0],
    POSTGRES_STATUS,
    "cli_v1a_qdrant_help",
    "cli_v1a_qdrant_unknown_subcommand",
    "cli_v1a_qdrant_install_bad_port",
    "cli_v1a_qdrant_status_unknown_option",
    REFUSED_INSTALLS[1],
    QDRANT_STATUS,
];

const FAKE_DAEMON: &str = r#"#!/bin/sh
case "$1 $2" in
    'managed-services refusal')
        : > "${0%/*}/refusal-called"
        printf '%s\n' 'Docker fixture refused' >&2
        exit 1
        ;;
    'status-read ')
        exec /bin/cat "${0%/*}/status.json"
        ;;
    'managed-services install')
        : > "${0%/*}/install-called"
        exit 97
        ;;
    *) exit 97 ;;
esac
"#;

fn fixture() -> Result<(TempDir, OperatorContext)> {
    let root = tempfile::tempdir()?;
    let bin_dir = root.path().join("bin");
    let gobby_home = root.path().join("home");
    fs::create_dir(&bin_dir)?;
    fs::create_dir(&gobby_home)?;
    let daemon = bin_dir.join("gdaemon");
    fs::write(&daemon, FAKE_DAEMON)?;
    fs::set_permissions(daemon, fs::Permissions::from_mode(0o700))?;
    let golden = CliGolden::load(POSTGRES_STATUS)?;
    let postgres: Value = serde_json::from_str(&golden.response.stdout)?;
    fs::write(
        bin_dir.join("status.json"),
        serde_json::to_vec(&json!({
            "postgres": postgres,
            "qdrant": {"installed": false, "healthy": false, "url": "http://localhost:16333"}
        }))?,
    )?;
    let context = OperatorContext {
        cwd: root.path().to_owned(),
        gobby_home,
        bin_dir,
        search_path: None,
        session: None,
        daemon_url: Some("http://127.0.0.1:0".into()),
    };
    Ok((root, context))
}

#[tokio::test]
async fn goldens_replay() -> Result<()> {
    let mut mismatches = Vec::new();
    for case in CASES {
        let (_root, context) = fixture()?;
        let mut golden = CliGolden::load(case)?;
        if REFUSED_INSTALLS.contains(&case) {
            // The native one-shot supplies the refusal on the inherited error stream.
            // The dispatcher's returned streams contain no Python traceback.
            golden.response.stderr.clear();
        }
        if case == QDRANT_STATUS {
            // The native refusal does not leave the compose file that made Python report yes.
            golden.response.stdout = golden
                .response
                .stdout
                .replace("Installed: yes", "Installed: no");
        }
        let output = run(&golden.invocation.argv, &context).await;
        if output.exit != golden.response.exit
            || output.stdout != golden.response.stdout
            || output.stderr != golden.response.stderr
        {
            mismatches.push(case);
        }
    }
    assert!(mismatches.is_empty(), "golden mismatches: {mismatches:?}");
    Ok(())
}

#[tokio::test]
async fn a_refused_install_writes_nothing() -> Result<()> {
    for case in REFUSED_INSTALLS {
        let (_root, context) = fixture()?;
        let golden = CliGolden::load(case)?;
        let output = run(&golden.invocation.argv, &context).await;
        assert_eq!(output.exit, golden.response.exit, "{case}");
        assert!(context.bin_dir.join("refusal-called").is_file(), "{case}");
        assert!(!context.bin_dir.join("install-called").exists(), "{case}");
        assert_eq!(fs::read_dir(&context.gobby_home)?.count(), 0, "{case}");
    }
    Ok(())
}
