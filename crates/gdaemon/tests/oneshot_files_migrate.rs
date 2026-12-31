//! Files migration via the stopped-daemon command, isolated from the operator home.
#![cfg(any(target_os = "linux", target_vendor = "apple"))]

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result};
use gobby_core::pid_file::{Role, claim_pid_file};
use gobby_projects::migration::OfflineMigration;
use serde_json::Value;

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gdaemon"));
    command
        .arg("files-migrate")
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("GOBBY_HOME", home);
    command
}

fn run(home: &Path) -> Result<Output> {
    Ok(command(home).output()?)
}

fn configure(home: &Path, yaml: &str) -> Result<()> {
    let path = home.join("bootstrap.yaml");
    fs::write(&path, yaml)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn local(root: &Path, home: &Path) -> Result<PathBuf> {
    let files = root.join("files");
    fs::DirBuilder::new().mode(0o700).create(&files)?;
    let path = serde_json::to_string(&files)?;
    configure(
        home,
        &format!("datastore_mode: local\nfiles_home: {path}\n"),
    )?;
    Ok(files)
}

#[test]
fn empty_migration_matches_the_recorded_python_report_except_attachment_layout() -> Result<()> {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let home = root.join("home");
    fs::DirBuilder::new().mode(0o700).create(&home)?;
    let files = local(&root, &home)?;
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/cli_v5b_files_migrate.json"
    ))?;
    let output = run(&home)?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let python_report = recording["response"]["stdout"]
        .as_str()
        .context("recorded stdout")?;
    let python_attachment = "\"_personal/attachments\"";
    assert_eq!(python_report.matches(python_attachment).count(), 1);
    // projects.files-migrate.final-layout covers this one entry in the frozen report.
    let native_report = python_report.replacen(python_attachment, "\"attachments\"", 1);
    assert_eq!(output.stdout, native_report.as_bytes());
    assert!(output.stderr.is_empty());
    assert!(files.join("USER.md").is_file());
    assert!(files.join("_personal/.gobby/project.json").is_file());
    assert!(files.join("_personal/notes").is_dir());
    assert!(files.join("_personal/reminders").is_dir());
    assert!(files.join("attachments").is_dir());
    assert!(!files.join("_personal/attachments").exists());
    let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)?;
    assert!(claim.is_some(), "maintenance claim releases");
    Ok(())
}

#[test]
fn migration_moves_the_legacy_profile_but_keeps_the_legacy_wiki() -> Result<()> {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let home = root.join("home");
    fs::DirBuilder::new().mode(0o700).create(&home)?;
    let files = local(&root, &home)?;
    let profile = home.join("personal/USER.md");
    let wiki = home.join("personal/wiki/page.md");
    fs::create_dir_all(wiki.parent().context("wiki parent")?)?;
    fs::write(&profile, b"legacy profile")?;
    fs::write(&wiki, b"legacy wiki")?;

    let output = command(&home)
        .env("GOBBY_AGENT_RUN_ID", "fixture-seat")
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["published"], serde_json::json!(["profile:USER.md"]));
    assert_eq!(report["rewritten_attachments"], 0);
    assert_eq!(report["unrewritten_attachments"], serde_json::json!([]));
    assert_eq!(fs::read(files.join("USER.md"))?, b"legacy profile");
    assert!(!profile.exists());
    assert_eq!(fs::read(wiki)?, b"legacy wiki");
    Ok(())
}

#[test]
fn migration_refuses_remote_mode_and_an_occupied_singleton_in_python_order() -> Result<()> {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let home = root.join("home");
    fs::DirBuilder::new().mode(0o700).create(&home)?;
    let files = local(&root, &home)?;
    let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)?.context("fixture claim")?;

    configure(
        &home,
        "datastore_mode: remote\nhub_daemon_url: https://hub.example.test\n",
    )?;
    let remote = run(&home)?;
    assert_eq!(remote.status.code(), Some(1));
    assert!(remote.stdout.is_empty());
    assert_eq!(remote.stderr, b"Error: files migrate is hub-local only\n");

    configure(&home, "datastore_mode: local\n")?;
    let invalid = run(&home)?;
    assert_eq!(invalid.status.code(), Some(1));
    assert_eq!(
        invalid.stderr,
        b"Error: files_home is required for datastore_mode: local\n"
    );

    let path = serde_json::to_string(&files)?;
    configure(
        &home,
        &format!("datastore_mode: local\nfiles_home: {path}\n"),
    )?;
    let alias = root.join("home-alias");
    symlink(&home, &alias)?;
    let busy = run(&alias)?;
    assert_eq!(busy.status.code(), Some(1));
    assert!(busy.stdout.is_empty());
    assert_eq!(
        busy.stderr,
        b"Error: cannot migrate while the hub daemon or another maintenance campaign is running\n"
    );
    assert_eq!(fs::read_dir(&files)?.count(), 0);
    drop(claim);

    let success = run(&alias)?;
    assert_eq!(success.status.code(), Some(0), "{:?}", success.stderr);
    assert!(files.join("USER.md").is_file());
    Ok(())
}

#[test]
fn migration_refuses_non_private_bootstrap_before_taking_a_lock() -> Result<()> {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let home = root.join("home");
    fs::DirBuilder::new().mode(0o700).create(&home)?;
    let files = local(&root, &home)?;
    fs::set_permissions(
        home.join("bootstrap.yaml"),
        fs::Permissions::from_mode(0o644),
    )?;

    let output = run(&home)?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"Error: bootstrap.yaml permissions must be 0600 (owner read/write only): file has 0o644\n"
    );
    assert!(!home.join("gobby.pid.lock").exists());
    assert_eq!(fs::read_dir(&files)?.count(), 0);
    Ok(())
}

#[test]
fn migration_refuses_a_home_replaced_after_bootstrap_admission() -> Result<()> {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let home = root.join("home");
    fs::DirBuilder::new().mode(0o700).create(&home)?;
    let files = local(&root, &home)?;
    let migration = OfflineMigration::prepare(&home)?;

    let held_home = root.join("held-home");
    fs::rename(&home, &held_home)?;
    fs::DirBuilder::new().mode(0o700).create(&home)?;
    let profile = home.join("personal/USER.md");
    fs::create_dir(home.join("personal"))?;
    fs::write(&profile, "replacement home")?;

    assert!(migration.run().is_err());
    assert_eq!(fs::read(&profile)?, b"replacement home");
    assert!(!home.join("gobby.pid.lock").exists());
    assert!(!held_home.join("gobby.pid.lock").exists());
    assert_eq!(fs::read_dir(&files)?.count(), 0);
    Ok(())
}

#[test]
fn migration_reads_the_current_bootstrap_after_taking_the_lock() -> Result<()> {
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let home = root.join("home");
    fs::DirBuilder::new().mode(0o700).create(&home)?;
    let stale = local(&root, &home)?;
    let profile = home.join("personal/USER.md");
    fs::create_dir(home.join("personal"))?;
    fs::write(&profile, b"legacy profile")?;
    let migration = OfflineMigration::prepare(&home)?;

    let current = root.join("current-files");
    fs::DirBuilder::new().mode(0o700).create(&current)?;
    fs::rename(home.join("bootstrap.yaml"), home.join("old-bootstrap.yaml"))?;
    let encoded = serde_json::to_string(&current)?;
    configure(
        &home,
        &format!("datastore_mode: local\nfiles_home: {encoded}\n"),
    )?;

    migration.run()?;
    assert_eq!(fs::read_dir(&stale)?.count(), 0);
    assert_eq!(fs::read(current.join("USER.md"))?, b"legacy profile");
    assert!(!profile.exists());
    Ok(())
}
