//! The dormant native build sweep only touches fixtures under the sealed home.

use std::fs::{self, File};
use std::path::Path;
use std::process::Output;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use assert_cmd::Command;
use gobby_core::postgres::connect_readwrite_without_grant;
use rustix::fs::{FlockOperation, flock};
use serde_json::Value;

use super::fixture_database::ready_database;
use super::oneshot_content_sync::{stderr, stdout, write_bootstrap};

const REPORT: &str = include_str!("../../../tests/contracts/v3/cli_v3_build_sweep_report.json");
const APPLY: &str = include_str!("../../../tests/contracts/v3/cli_v3_build_sweep_apply_aged.json");
const MACHINE: &str = "2d29e353-4ab8-4876-9930-4bde2f027690";
const PROJECT: &str = "9a8aeb22-a208-487f-b497-d32e79027690";

fn prepare_home(home: &Path, url: &str) -> Result<()> {
    write_bootstrap(home, url)?;
    fs::write(home.join("machine_id"), MACHINE)?;
    Ok(())
}

fn run(home: &Path, url: &str, options: &[&str]) -> Result<Output> {
    let mut command = Command::cargo_bin("gdaemon")?;
    command
        .env_clear()
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("DATABASE_URL", url)
        .env("GOBBY_DATABASE_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(home)
        .arg("build-sweep")
        .args(options)
        .timeout(Duration::from_secs(60));
    Ok(command.output()?)
}

#[test]
fn build_sweep_matches_the_python_recordings_in_a_temporary_home() -> Result<()> {
    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let canonical_home = home.path().canonicalize()?;
    let root = canonical_home.as_path();
    prepare_home(root, database.url())?;
    let stale = root.join("cache/sandbox/cargo-target/cli-fixture-stale");

    for (recording, options, apply) in [
        (REPORT, &["--json"][..], false),
        (APPLY, &["--apply", "--json"][..], true),
    ] {
        if apply {
            fs::create_dir_all(&stale)?;
            let artifact = stale.join("build.txt");
            fs::write(&artifact, b"synthetic build output\n")?;
            let aged = UNIX_EPOCH + Duration::from_secs(946_684_800);
            File::open(&artifact)?.set_modified(aged)?;
            File::open(&stale)?.set_modified(aged)?;
        }

        let expected: Value = serde_json::from_str(recording)?;
        let output = run(root, database.url(), options)?;
        let name = expected["name"].as_str().expect("recording name");
        let response = &expected["response"];
        assert_eq!(
            output.status.code().map(i64::from),
            response["exit"].as_i64(),
            "{name}: {}",
            stderr(&output)
        );
        assert_eq!(stderr(&output), response["stderr"].as_str().unwrap());
        assert_eq!(
            stdout(&output).replace(root.to_str().expect("UTF-8 fixture"), "@root:home@"),
            response["stdout"].as_str().unwrap(),
            "{name}"
        );
        assert!(!stale.exists(), "{name}");
    }
    Ok(())
}

#[test]
fn build_sweep_keeps_cache_links_and_recent_builds_when_applying() -> Result<()> {
    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let canonical_home = home.path().canonicalize()?;
    let root = canonical_home.as_path();
    prepare_home(root, database.url())?;

    let cache = root.join("cache/sandbox/cargo-target");
    fs::create_dir_all(cache.join("recent"))?;
    fs::write(cache.join("recent/output"), b"recent")?;
    fs::write(cache.join("not-a-directory"), b"outside cargo")?;
    let outside = root.join("external");
    fs::create_dir(&outside)?;
    fs::write(outside.join("keep"), b"safe")?;
    std::os::unix::fs::symlink(&outside, cache.join("link"))?;

    let output = run(root, database.url(), &["--apply", "--json"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    let findings: Vec<Value> = serde_json::from_str(stdout(&output))?;
    let actions: Vec<_> = findings
        .iter()
        .map(|finding| finding["action"].as_str().expect("finding action"))
        .collect();
    assert_eq!(actions, ["refused", "refused", "keep-recent"]);
    assert!(cache.join("link").is_symlink());
    assert_eq!(fs::read(outside.join("keep"))?, b"safe");
    assert_eq!(fs::read(cache.join("not-a-directory"))?, b"outside cargo");
    assert_eq!(fs::read(cache.join("recent/output"))?, b"recent");
    Ok(())
}

#[test]
fn build_sweep_refuses_a_locked_target_in_a_completed_workspace() -> Result<()> {
    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let canonical_home = home.path().canonicalize()?;
    let root = canonical_home.as_path();
    prepare_home(root, database.url())?;

    let mut client = connect_readwrite_without_grant(database.url())?;
    client.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'fixture')",
        &[&PROJECT],
    )?;
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES \
         ('4d665474-b9c8-42c2-a999-1b28e5027690', 'sweep@example.test', 'Fixture', 'fixture')",
        &[],
    )?;
    client.execute(
        "INSERT INTO machines (id, hostname, os, owner_user_id) VALUES \
         ($1::text::uuid, 'fixture', 'fixture', '4d665474-b9c8-42c2-a999-1b28e5027690')",
        &[&MACHINE],
    )?;
    client.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) \
         VALUES ('b61719f6-421c-4629-8f00-2e1b35027690', 'sweep-fixture', $1::text::uuid, \
                 'codex', $2::text::uuid, 7, 'completed')",
        &[&MACHINE, &PROJECT],
    )?;
    fs::create_dir(root.join(".gobby"))?;
    fs::write(
        root.join(".gobby/project.json"),
        serde_json::json!({"id": PROJECT, "name": "fixture"}).to_string(),
    )?;
    let receipt = root.join("agents_workspaces/fixture.git");
    fs::create_dir_all(&receipt)?;
    fs::write(
        receipt.join("workspace-project.json"),
        serde_json::json!({"project_id": PROJECT, "name": "fixture"}).to_string(),
    )?;
    let target = root.join("agents_workspaces/fixture/example/session-7/target");
    fs::create_dir_all(target.join("debug/deps"))?;
    fs::write(
        target.join("CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    )?;
    fs::write(target.join(".rustc_info.json"), b"{}")?;
    let artifact = target.join("debug/deps/example-0123456789abcdef.d");
    fs::write(&artifact, b"build data\n")?;
    let lock = File::create(target.join("debug/.cargo-lock"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;

    let output = run(root, database.url(), &["--apply", "--json"])?;
    assert!(output.status.success(), "{}", stderr(&output));
    let findings: Vec<Value> = serde_json::from_str(stdout(&output))?;
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0]["session"], 7);
    assert_eq!(findings[0]["action"], "refused");
    let errno = rustix::io::Errno::WOULDBLOCK.raw_os_error();
    assert_eq!(
        findings[0]["detail"],
        format!("[Errno {errno}] Resource temporarily unavailable")
    );
    assert_eq!(fs::read(artifact)?, b"build data\n");
    Ok(())
}
