use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use super::super::world::{Fixture, PROJECT_HOME};
use super::create;

const CLONE_GIT_SPY_DIR: &str = "GOBBY_CLONE_GIT_SPY_DIR";
const CLONE_GIT_SPY_TEST: &str =
    "ag4_checkouts_create::clones::defense::clone_create_refuses_unsafe_inputs_before_git";
const CLONE_PASSWORD_MARKER: &str = "fixture-secret-27407";

// Isolate PATH and tracing in a child test process. The Git wrapper forwards fixture
// setup commands, then records invocations without running them once the probe is armed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_refuses_unsafe_inputs_before_git() -> Result<()> {
    if let Some(directory) = std::env::var_os(CLONE_GIT_SPY_DIR) {
        return assert_pre_git_clone_refusals(Path::new(&directory)).await;
    }

    let bin = tempfile::tempdir()?;
    let path = std::env::var_os("PATH").context("test PATH")?;
    let git = std::env::split_paths(&path)
        .map(|directory| directory.join("git"))
        .find(|program| program.is_file())
        .context("Git for fixture setup")?;
    let wrapper = bin.path().join("git");
    std::fs::write(bin.path().join("real-git"), format!("{}\n", git.display()))?;
    std::fs::write(
        &wrapper,
        "#!/bin/sh\n\
         dir=${0%/*}\n\
         if test -f \"$dir/armed\"; then\n\
         : > \"$dir/invoked\"\n\
         exit 1\n\
         fi\n\
         IFS= read -r real < \"$dir/real-git\"\n\
         exec \"$real\" \"$@\"\n",
    )?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))?;
    let path = std::env::join_paths(
        std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&path)),
    )?;
    let mut child = tokio::process::Command::new(std::env::current_exe()?);
    child
        .args(["--exact", CLONE_GIT_SPY_TEST, "--nocapture"])
        .env("PATH", path)
        .env(CLONE_GIT_SPY_DIR, bin.path())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(60), child.output()).await??;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains(CLONE_PASSWORD_MARKER) && !stderr.contains(CLONE_PASSWORD_MARKER),
        "the supplied password was disclosed in subprocess diagnostics"
    );
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("1 passed"),
        "isolated clone probe did not run"
    );
    Ok(())
}

async fn assert_pre_git_clone_refusals(spy: &Path) -> Result<()> {
    tracing_subscriber::registry()
        .with(Targets::new().with_target("gobby_", tracing::Level::DEBUG))
        .with(tracing_subscriber::fmt::layer().with_ansi(false))
        .try_init()
        .map_err(|_| anyhow::anyhow!("cannot capture clone probe diagnostics"))?;
    let fixture = Fixture::open_default().await?;
    let before = fixture.rows().await?;
    let path = fixture.root.join("untouched-parent");
    std::fs::create_dir(&path)?;
    std::fs::write(path.join("sentinel"), b"unchanged")?;
    let armed = spy.join("armed");
    let invoked = spy.join("invoked");
    std::fs::write(&armed, b"")?;
    let control = gobby_core::git_child::run_git(
        &fixture.repo,
        &[std::ffi::OsString::from("--version")],
        None,
        Duration::from_secs(5),
    )?;
    assert_eq!(
        control.status,
        gobby_core::git_child::GitExit::Code(1),
        "Git probe must intercept the command"
    );
    std::fs::remove_file(&invoked)?;

    let mut failures = Vec::new();
    let password_url = format!("https://user:{CLONE_PASSWORD_MARKER}@example.invalid/repo");
    let token_url = format!("https://{CLONE_PASSWORD_MARKER}@example.invalid/repo");
    for (case, arguments) in [
        ("option-like branch", json!({"branch_name": "--version"})),
        (
            "option-like remote",
            json!({"branch_name": "fixture", "remote_url": "--version"}),
        ),
        (
            "external-helper remote",
            json!({"branch_name": "fixture", "remote_url": "ext::"}),
        ),
        (
            "password-bearing remote",
            json!({"branch_name": "fixture", "remote_url": password_url}),
        ),
        (
            "username-only HTTP credential",
            json!({"branch_name": "fixture", "remote_url": token_url}),
        ),
    ] {
        let reply = create(&fixture, &arguments).await;
        if invoked.exists() {
            failures.push(format!("{case} reached Git"));
            std::fs::remove_file(&invoked)?;
        }
        assert!(
            !reply.to_string().contains(CLONE_PASSWORD_MARKER),
            "{case} disclosed the supplied password"
        );
        if reply["result"]["error_code"] != "invalid_clone_argument" {
            failures.push(format!("{case} did not receive the clone argument refusal"));
        }
    }
    let project = fixture.home.join("clones").join(PROJECT_HOME);
    std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o775))?;
    let reply = create(&fixture, &json!({"branch_name": "shared-parent"})).await;
    if reply["result"]["error_code"] != "clone_path_outside_root" {
        failures.push("writable managed parent did not receive the clone path refusal".into());
    }
    if invoked.exists() {
        failures.push("a writable managed parent reached Git".into());
        std::fs::remove_file(&invoked)?;
    }
    std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o755))?;
    let original = fixture.root.join("original-clones");
    std::fs::rename(&project, original)?;
    std::os::unix::fs::symlink(&path, &project)?;
    let reply = create(&fixture, &json!({"branch_name": "linked-parent"})).await;
    if reply["result"]["error_code"] != "clone_path_outside_root" {
        failures.push("linked managed parent did not receive the clone path refusal".into());
    }
    if invoked.exists() {
        failures.push("a linked managed parent reached Git".into());
    }
    assert_eq!(std::fs::read(path.join("sentinel"))?, b"unchanged");
    assert!(!path.join("linked-parent").exists());
    let after = fixture.rows().await?;
    assert!(!after.to_string().contains(CLONE_PASSWORD_MARKER));
    assert_eq!(after, before);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_clone_persists_the_origin_without_http_userinfo() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let config = fixture.repo.join(".git/config");
    let original = format!("file://{}", fixture.root.join("remote.git").display());
    let source = std::fs::read_to_string(&config)?;
    assert!(source.contains(&original));
    let remote = "https://example.invalid/repo";
    let token_origin = format!("https://{CLONE_PASSWORD_MARKER}@example.invalid/repo");
    std::fs::write(&config, source.replace(&original, &token_origin))?;

    let reply = create(&fixture, &json!({"branch_name": "credential-free"})).await;
    assert!(
        !reply.to_string().contains(CLONE_PASSWORD_MARKER),
        "clone reply disclosed the origin token"
    );
    assert_eq!(reply["result"]["clone"]["remote_url"], remote, "{reply}");
    let rows = fixture.rows().await?;
    assert!(!rows.to_string().contains(CLONE_PASSWORD_MARKER));
    let created = rows["clones"]
        .as_array()
        .context("clone rows")?
        .iter()
        .find(|row| row["id"] == reply["result"]["clone"]["id"])
        .context("the published clone row")?;
    assert_eq!(created["remote_url"], remote);
    Ok(())
}
