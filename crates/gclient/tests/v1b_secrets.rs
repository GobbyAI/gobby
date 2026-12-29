#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

#[path = "support/cli_golden.rs"]
mod cli_golden;

use cli_golden::CliGolden;

fn operator(home: &std::path::Path) -> Result<Command> {
    let executable = home.join("gobby");
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &executable)?;
    let bin = home.join("bin");
    std::fs::create_dir(&bin)?;
    let mut command = Command::new(executable);
    command
        .env_clear()
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_NATIVE_BIN_DIR", bin)
        .current_dir(home);
    Ok(command)
}

#[test]
fn help_and_unknown_subcommand_replay_without_a_daemon() -> Result<()> {
    for name in ["cli_v1b_secrets_help", "cli_v1b_secrets_unknown_subcommand"] {
        let home = tempfile::tempdir()?;
        let golden = CliGolden::load(name)?;
        assert!(
            golden.invocation.cwd.is_none(),
            "offline replay expects a fixture without a fixed working directory"
        );
        let output = operator(home.path())?
            .args(&golden.invocation.argv)
            .output()?;
        golden.assert_output(
            output
                .status
                .code()
                .context("secrets dispatch exited by signal")?,
            std::str::from_utf8(&output.stdout)?,
            std::str::from_utf8(&output.stderr)?,
        );
    }
    Ok(())
}

#[test]
fn set_from_stdin_passes_the_value_only_on_child_stdin() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut command = operator(home.path())?;
    let daemon = home.path().join("bin/gdaemon");
    std::fs::write(
        &daemon,
        r#"#!/bin/sh
[ "$1" = secrets ] && [ "$2" = set ] && [ "$3" = cli_v1b_stored ] || exit 7
shift 3
scope=
desc=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --stdin) shift ;;
        --global) scope=global; shift ;;
        -d|--description) [ "$#" -ge 2 ] || exit 8; desc=$2; shift 2 ;;
        *) exit 8 ;;
    esac
done
[ "$scope" = global ] && [ "$desc" = 'Synthetic CLI value' ] || exit 9
IFS= read -r value || [ -n "$value" ] || exit 10
[ "$value" = synthetic-cli-value ] || exit 11
printf '%s\n' 'Received 19 characters.' "Stored secret 'cli_v1b_stored' (scope: global)."
"#,
    )?;
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755))?;

    let golden = CliGolden::load("cli_v1b_secrets_set_global")?;
    let mut child = command
        .args(&golden.invocation.argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let input = golden
        .invocation
        .stdin
        .as_deref()
        .context("recorded stdin")?;
    let written = child
        .stdin
        .take()
        .context("piped stdin")?
        .write_all(input.as_bytes());
    let output = child.wait_with_output()?;
    let stdout = std::str::from_utf8(&output.stdout)?;
    let stderr = std::str::from_utf8(&output.stderr)?;
    assert!(
        !stdout.contains(input.trim()) && !stderr.contains(input.trim()),
        "the operator must not print the value"
    );
    golden.assert_output(
        output
            .status
            .code()
            .context("secrets set exited by signal")?,
        stdout,
        stderr,
    );
    written.context("write synthetic value to operator stdin")?;
    Ok(())
}
