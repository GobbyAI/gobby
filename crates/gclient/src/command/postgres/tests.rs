use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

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
    let canonical = root.path().canonicalize()?;
    let bin_dir = canonical.join("bin");
    let gobby_home = canonical.join("home");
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
        config_path: None,
        cwd: canonical,
        gobby_home,
        bin_dir,
        search_path: None,
        session: None,
        daemon_url: Some("http://127.0.0.1:0".into()),
        cargo_target_dir: None,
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

#[tokio::test]
async fn an_unavailable_preflight_does_not_create_the_home() -> Result<()> {
    for case in REFUSED_INSTALLS {
        for present in [false, true] {
            let (_root, context) = fixture()?;
            let daemon = context.bin_dir.join("gdaemon");
            if present {
                fs::write(daemon, "#!/bin/sh\nkill -KILL $$\n")?;
            } else {
                fs::remove_file(daemon)?;
            }
            fs::remove_dir(&context.gobby_home)?;

            let golden = CliGolden::load(case)?;
            let output = run(&golden.invocation.argv, &context).await;
            assert_ne!(output.exit, 0, "{case}, daemon present: {present}");
            assert!(
                !context.gobby_home.exists(),
                "{case}, daemon present: {present}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn install_does_not_write_through_a_services_symlink() -> Result<()> {
    for case in REFUSED_INSTALLS {
        let (root, context) = fixture()?;
        fs::write(
            context.bin_dir.join("gdaemon"),
            FAKE_DAEMON.replace("exit 1", "exit 0"),
        )?;
        let outside = root.path().join("outside");
        fs::create_dir(&outside)?;
        symlink(&outside, context.gobby_home.join("services"))?;

        let golden = CliGolden::load(case)?;
        let output = run(&golden.invocation.argv, &context).await;
        assert_ne!(output.exit, 0, "{case}");
        assert!(context.bin_dir.join("refusal-called").is_file(), "{case}");
        assert!(!context.bin_dir.join("install-called").exists(), "{case}");
        assert_eq!(fs::read_dir(outside)?.count(), 0, "{case}");
    }
    Ok(())
}

#[tokio::test]
async fn an_admitted_install_writes_private_assets_before_dispatch() -> Result<()> {
    for case in REFUSED_INSTALLS {
        let (_root, context) = fixture()?;
        fs::write(
            context.bin_dir.join("gdaemon"),
            FAKE_DAEMON.replace("exit 1", "exit 0").replace(
                "        exit 97",
                "        test -f \"$GOBBY_HOME/services/docker-compose.services.yml\"",
            ),
        )?;
        let golden = CliGolden::load(case)?;
        let output = run(&golden.invocation.argv, &context).await;
        assert_eq!(output.exit, 0, "{case}");
        assert!(context.bin_dir.join("install-called").is_file(), "{case}");
        let services = context.gobby_home.join("services");
        let manifest = services.join("docker-compose.services.yml");
        assert_eq!(fs::metadata(&services)?.permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(manifest)?.permissions().mode() & 0o777, 0o600);
    }
    Ok(())
}
