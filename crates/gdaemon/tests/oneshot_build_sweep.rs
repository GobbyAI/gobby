//! The dormant native build sweep only touches fixtures under the sealed home.

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Output};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use assert_cmd::Command;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::oneshot::build_sweep::{Options, run_admitted};
use rustix::fs::{FlockOperation, flock};
use serde_json::Value;

use super::fixture_database::ready_database;
use super::oneshot_content_sync::{stderr, write_bootstrap};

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

fn admitted(options: Options, root: &Path, url: &str) -> Result<String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_admitted(options, root, root, url))
}

#[test]
fn build_sweep_matches_the_python_recordings_in_a_temporary_home() -> Result<()> {
    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let canonical_home = home.path().canonicalize()?;
    let root = canonical_home.as_path();
    prepare_home(root, database.url())?;
    let stale = root.join("cache/sandbox/cargo-target/cli-fixture-stale");

    for (recording, apply) in [(REPORT, false), (APPLY, true)] {
        if apply {
            fs::create_dir_all(&stale)?;
            let artifact = stale.join("build.txt");
            fs::write(&artifact, b"synthetic build output\n")?;
            let aged = UNIX_EPOCH + Duration::from_secs(946_684_800);
            File::open(&artifact)?.set_modified(aged)?;
            File::open(&stale)?.set_modified(aged)?;
        }

        let expected: Value = serde_json::from_str(recording)?;
        let output = admitted(Options { apply, json: true }, root, database.url())?;
        let name = expected["name"].as_str().expect("recording name");
        let response = &expected["response"];
        assert_eq!(response["exit"], 0);
        assert_eq!(response["stderr"], "");
        assert_eq!(
            output.replace(root.to_str().expect("UTF-8 fixture"), "@root:home@"),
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

    let output = admitted(
        Options {
            apply: true,
            json: true,
        },
        root,
        database.url(),
    )?;
    let findings: Vec<Value> = serde_json::from_str(&output)?;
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

fn seed_workspace(root: &Path, url: &str) -> Result<()> {
    let mut client = connect_readwrite_without_grant(url)?;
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
    Ok(())
}

#[test]
fn build_sweep_refuses_a_locked_target_in_a_completed_workspace() -> Result<()> {
    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let canonical_home = home.path().canonicalize()?;
    let root = canonical_home.as_path();
    prepare_home(root, database.url())?;
    seed_workspace(root, database.url())?;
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

    let output = admitted(
        Options {
            apply: true,
            json: true,
        },
        root,
        database.url(),
    )?;
    let findings: Vec<Value> = serde_json::from_str(&output)?;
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

#[test]
fn workspace_inventory_refuses_unknown_output_and_removes_only_recognized_output() -> Result<()> {
    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    prepare_home(&root, database.url())?;
    seed_workspace(&root, database.url())?;
    let target = root.join("agents_workspaces/fixture/example/history/session-7/target");
    let deps = target.join("debug/deps");
    fs::create_dir_all(&deps)?;
    let tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
    fs::write(target.join("CACHEDIR.TAG"), tag)?;
    fs::write(target.join(".rustc_info.json"), b"{}")?;
    File::create(target.join("debug/.cargo-lock"))?;
    let outside = root.join("external");
    fs::write(&outside, b"safe")?;
    fs::write(deps.join("one"), b"Cargo output")?;
    fs::hard_link(deps.join("one"), deps.join("two"))?;
    let symlink = target.join("debug/outside");
    std::os::unix::fs::symlink(&outside, &symlink)?;
    fs::write(deps.join(".GIT"), b"foreign")?;

    let options = || Options {
        apply: true,
        json: true,
    };
    let findings: Vec<Value> = serde_json::from_str(&admitted(options(), &root, database.url())?)?;
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["action"], "refused");
    assert_eq!(
        findings[0]["detail"],
        "unrecognized Cargo output: debug/deps/.GIT"
    );
    assert_eq!(fs::read(deps.join(".GIT"))?, b"foreign");
    fs::remove_file(deps.join(".GIT"))?;

    let session = target.parent().expect("Cargo target parent");
    let git = |args: &[&str]| -> Result<()> {
        let output = std::process::Command::new("git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(session)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()?;
        anyhow::ensure!(output.status.success(), "{}", stderr(&output));
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&["add", "--", "target/debug/deps/one"])?;
    let tracked: Vec<Value> = serde_json::from_str(&admitted(options(), &root, database.url())?)?;
    assert_eq!(tracked.len(), 1);
    assert_eq!(tracked[0]["action"], "refused");
    assert_eq!(tracked[0]["detail"], "Git tracks files in the Cargo target");
    assert_eq!(fs::read(deps.join("one"))?, b"Cargo output");
    git(&["rm", "--cached", "--", "target/debug/deps/one"])?;

    let report: Vec<Value> = serde_json::from_str(&admitted(
        Options {
            apply: false,
            json: true,
        },
        &root,
        database.url(),
    )?)?;
    assert_eq!(report.len(), 1);
    assert_eq!(report[0]["action"], "would-remove");
    let expected_size = tag.len() + 2 + b"Cargo output".len() + outside.as_os_str().len();
    assert_eq!(report[0]["size_bytes"], expected_size);
    assert_eq!(
        report[0]["profile_files"],
        serde_json::json!(["debug/outside"])
    );
    assert!(symlink.is_symlink());
    let applied: Vec<Value> = serde_json::from_str(&admitted(options(), &root, database.url())?)?;
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0]["action"], "removed", "{applied:?}");
    assert!(!target.exists());
    assert_eq!(fs::read(outside)?, b"safe");
    Ok(())
}

#[test]
fn public_build_sweep_stays_held_before_opening_the_hub_or_removing_files() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    let target = root.join("cache/sandbox/cargo-target/stale");
    fs::create_dir_all(&target)?;
    let artifact = target.join("keep");
    fs::write(&artifact, b"safe")?;
    File::open(&artifact)?.set_modified(UNIX_EPOCH)?;
    File::open(&target)?.set_modified(UNIX_EPOCH)?;

    let output = run(&root, "invalid-hub-url", &["--apply", "--json"])?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error = stderr(&output);
    assert!(
        error.contains("build-sweep is not active yet") || error.contains("spawned_agent_refused"),
        "{error}"
    );
    assert_eq!(fs::read(artifact)?, b"safe");
    Ok(())
}

#[test]
fn build_sweep_keeps_the_python_cache_key_for_a_registered_dangling_alias() -> Result<()> {
    use gobby_daemon::nodes::agents::sandbox::checkout_component;

    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    prepare_home(&root, database.url())?;
    seed_workspace(&root, database.url())?;
    let aliases = root.join("aliases");
    fs::create_dir(&aliases)?;
    let alias = aliases.join("checkout-alias");
    std::os::unix::fs::symlink("../offline/checkout", &alias)?;
    let destination = root.join("offline/checkout");
    assert!(alias.is_symlink() && !destination.exists());
    connect_readwrite_without_grant(database.url())?.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&MACHINE, &PROJECT, &alias.to_str().expect("UTF-8 checkout alias")],
    )?;
    // The Python key hashes the resolved destination, even though its directory is absent.
    let target = root
        .join("cache/cargo-target-v2")
        .join(PROJECT)
        .join(checkout_component(&destination));
    fs::create_dir_all(&target)?;
    let artifact = target.join("output");
    fs::write(&artifact, b"registered checkout output")?;
    let then = UNIX_EPOCH + Duration::from_secs(946_684_800);
    File::open(&artifact)?.set_modified(then)?;
    File::open(&target)?.set_modified(then)?;

    let output = admitted(
        Options {
            apply: false,
            json: true,
        },
        &root,
        database.url(),
    )?;
    let findings: Vec<Value> = serde_json::from_str(&output)?;
    assert_eq!(findings.len(), 1, "{output}");
    assert_eq!(findings[0]["action"], "keep-live", "{output}");
    assert_eq!(fs::read(artifact)?, b"registered checkout output");
    Ok(())
}

struct FixtureProcess(Child);

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn build_sweep_keeps_an_aged_orphan_with_a_held_cargo_lock() -> Result<()> {
    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    prepare_home(&root, database.url())?;
    let target = root.join("cache/sandbox/cargo-target/orphan");
    let profile = target.join("debug");
    fs::create_dir_all(&profile)?;
    let artifact = profile.join("output");
    fs::write(&artifact, b"still in use")?;
    let lock_path = profile.join(".cargo-lock");
    File::create(&lock_path)?;
    let then = UNIX_EPOCH + Duration::from_secs(946_684_800);
    for path in [&lock_path, &artifact, &profile, &target] {
        File::open(path)?.set_modified(then)?;
    }

    let output = admitted(
        Options {
            apply: false,
            json: true,
        },
        &root,
        database.url(),
    )?;
    let findings: Vec<Value> = serde_json::from_str(&output)?;
    assert_eq!(findings[0]["action"], "would-remove", "{output}");

    // The existing lock can become busy without changing the inventory's timestamps.
    let lock = File::open(&lock_path)?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    let output = admitted(
        Options {
            apply: true,
            json: true,
        },
        &root,
        database.url(),
    )?;
    let findings: Vec<Value> = serde_json::from_str(&output)?;
    assert_eq!(findings[0]["action"], "refused", "{output}");
    assert!(
        findings[0]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Resource temporarily unavailable")),
        "{output}"
    );
    assert_eq!(fs::read(artifact)?, b"still in use");
    assert!(lock_path.is_file(), "the active lock must remain linked");
    Ok(())
}

#[test]
fn build_sweep_keeps_a_running_test_executable_above_the_budget() -> Result<()> {
    use gobby_daemon::nodes::agents::sandbox::checkout_component;

    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    prepare_home(&root, database.url())?;
    seed_workspace(&root, database.url())?;
    let checkout = root.join("checkout");
    fs::create_dir(&checkout)?;
    connect_readwrite_without_grant(database.url())?.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&MACHINE, &PROJECT, &checkout.to_str().expect("UTF-8 checkout")],
    )?;
    let profile = root
        .join("cache/cargo-target-v2")
        .join(PROJECT)
        .join(checkout_component(&checkout))
        .join("debug");
    fs::create_dir_all(profile.join("deps"))?;
    for hash in ["0123456789abcdef", "fedcba9876543210"] {
        let fingerprint = profile.join(".fingerprint").join(format!("fixture-{hash}"));
        fs::create_dir_all(&fingerprint)?;
        fs::write(fingerprint.join("test-bin-fixture"), b"test fixture")?;
    }
    let running = profile.join("deps/fixture-0123456789abcdef");
    fs::copy("/bin/sleep", &running)?;
    #[cfg(target_os = "macos")]
    {
        // The copied system executable needs a local signature outside /bin.
        let signing = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&running)
            .timeout(Duration::from_secs(10))
            .output()?;
        assert!(signing.status.success(), "{}", stderr(&signing));
    }
    let original = fs::read(&running)?;
    let sparse = profile.join("deps/fixture-fedcba9876543210");
    File::create(&sparse)?.set_len(8 * 1024 * 1024 * 1024)?;
    fs::set_permissions(&sparse, fs::Permissions::from_mode(0o700))?;
    let then = UNIX_EPOCH + Duration::from_secs(946_684_800);
    File::open(&running)?.set_modified(then)?;
    File::open(&sparse)?.set_modified(then + Duration::from_secs(60))?;

    let mut child = FixtureProcess(std::process::Command::new(&running).arg("60").spawn()?);
    assert!(
        child.0.try_wait()?.is_none(),
        "fixture executable must be running"
    );
    let output = admitted(
        Options {
            apply: true,
            json: true,
        },
        &root,
        database.url(),
    )?;
    let status = child.0.try_wait()?;
    assert!(
        status.is_none(),
        "fixture executable exited with {status:?}: {output}"
    );
    let findings: Vec<Value> = serde_json::from_str(&output)?;
    assert!(
        findings.iter().any(
            |finding| finding["path"] == running.to_string_lossy().as_ref()
                && finding["action"] == "refused"
        ),
        "{output}"
    );
    assert_eq!(fs::read(&running)?, original);
    Ok(())
}

#[test]
fn build_sweep_keeps_workspace_if_receipt_retires_during_final_git_check() -> Result<()> {
    const CHILD_URL: &str = "GOBBY_SWEEP_TEST_LATE_RECEIPT_URL";
    const CHILD_ROOT: &str = "GOBBY_SWEEP_TEST_LATE_RECEIPT_ROOT";
    const TEST: &str = "oneshot_build_sweep::build_sweep_keeps_workspace_if_receipt_retires_during_final_git_check";
    const TARGET: &str = "agents_workspaces/fixture/example/session-7/target";
    const RECEIPT: &str = "agents_workspaces/fixture.git/workspace-project.json";

    if let (Ok(url), Some(root)) = (std::env::var(CHILD_URL), std::env::var_os(CHILD_ROOT)) {
        let root = Path::new(&root);
        let output = admitted(
            Options {
                apply: true,
                json: true,
            },
            root,
            &url,
        )?;
        assert!(
            root.join(RECEIPT).with_extension("retired").is_file(),
            "the second Git probe must retire the receipt"
        );
        assert_eq!(
            fs::read(root.join(TARGET).join("debug/keep"))
                .ok()
                .as_deref(),
            Some(&b"unsaved fixture"[..]),
            "{output}"
        );
        let findings: Vec<Value> = serde_json::from_str(&output)?;
        assert_eq!(findings[0]["action"], "refused", "{output}");
        assert_eq!(
            findings[0]["detail"], "workspace ownership or session status changed",
            "{output}"
        );
        return Ok(());
    }

    let database = ready_database().expect("isolated fixture database");
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    prepare_home(&root, database.url())?;
    seed_workspace(&root, database.url())?;
    let target = root.join(TARGET);
    fs::create_dir_all(target.join("debug"))?;
    fs::create_dir(target.parent().expect("session directory").join(".git"))?;
    fs::write(
        target.join("CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    )?;
    fs::write(target.join(".rustc_info.json"), b"{}")?;
    File::create(target.join("debug/.cargo-lock"))?;
    fs::write(target.join("debug/keep"), b"unsaved fixture")?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let git = bin.join("git");
    fs::write(&git, b"#!/bin/sh\nif [ -f \"$SWEEP_GIT_MARKER\" ]; then\n  exec /bin/mv \"$SWEEP_RECEIPT\" \"$SWEEP_RETIRED\"\nfi\n: > \"$SWEEP_GIT_MARKER\"\n")?;
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700))?;
    let path = std::env::join_paths([
        bin.as_path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
        Path::new("/usr/sbin"),
        Path::new("/sbin"),
    ])?;
    let receipt = root.join(RECEIPT);
    let mut tester = Command::new(std::env::current_exe()?);
    tester
        .env_clear()
        .env(CHILD_ROOT, &root)
        .env(CHILD_URL, database.url())
        .env("HOME", &root)
        .env("PATH", path)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("SWEEP_RECEIPT", &receipt)
        .env("SWEEP_RETIRED", receipt.with_extension("retired"))
        .env("SWEEP_GIT_MARKER", root.join("first-git-check"))
        .current_dir(&root)
        .args(["--exact", TEST, "--nocapture"])
        .timeout(Duration::from_secs(45));
    let output = tester.output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        stderr(&output)
    );
    assert!(
        receipt.with_extension("retired").is_file(),
        "the child fixture must reach the second Git check"
    );
    Ok(())
}
