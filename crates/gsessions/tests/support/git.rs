use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use anyhow::{Result, ensure};

/// The environment for fixture Git commands, without the machine's Git configuration.
pub fn git_environment() -> Vec<(OsString, OsString)> {
    let mut environment = vec![
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "".into()),
    ];
    for name in ["PATH", "SystemRoot"] {
        if let Some(value) = std::env::var_os(name) {
            environment.push((name.into(), value));
        }
    }
    environment
}

pub fn git(dir: &Path, args: &[&str], date: Option<&str>) -> Result<String> {
    let mut command = Command::new("git");
    command
        .env_clear()
        .current_dir(dir)
        .envs(git_environment())
        .args([
            "-c",
            "user.name=Session Fixture",
            "-c",
            "user.email=session@example.test",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args);
    if let Some(date) = date {
        command
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "fixture Git command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}
