//! `gdaemon hub-backup`.

#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use assert_cmd::Command;
use clap::Parser as _;
use gobby_daemon::oneshot::hub_backup::{Options, run_admitted};
use gobby_maintenance::hub_backup::rehearsal::PROFILE_ENV;
use gobby_maintenance::postgres_backup::PostgresBackup;

const MARKERS: [&str; 4] = [
    "GOBBY_AGENT_RUN_ID",
    "GOBBY_MANAGED_EXECUTION_ID",
    "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
    "GOBBY_AGENT_API_TOKEN",
];
const COPY: &str = "GOBBY_FIXTURE_HUB_BACKUP_ADMISSION";
const ACCOUNT: &str = "GOBBY_FIXTURE_HUB_BACKUP_ACCOUNT";
const UNPROVEN: &str = "spawned_agent_refused: no spawn marker and no readable operator \
                        credential; daemon activation follows the configured owner";

#[derive(clap::Parser)]
struct Line {
    #[command(flatten)]
    options: Options,
}

#[test]
fn callers_are_admitted_first() -> anyhow::Result<()> {
    if let Some(action) = std::env::var_os(COPY) {
        let arguments = match action.to_str() {
            Some("run") => vec!["hub-backup", "run"],
            Some("preflight") => vec!["hub-backup", "preflight", "--output", "unused"],
            Some("restore") => vec!["hub-backup", "restore", "unused"],
            Some("missing-action") => vec!["hub-backup"],
            _ => anyhow::bail!("unexpected admission fixture"),
        };
        let line = Line::try_parse_from(arguments)?;
        let account = PathBuf::from(std::env::var_os(ACCOUNT).expect("fixture account home"));
        std::process::exit(run_admitted(line.options, |operation| {
            gobby_core::activation::refusal_for_test(operation, &account)
        }));
    }
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    fs::create_dir(&home)?;
    let docker = root.path().join("docker");
    let contacted = root.path().join("docker-contacted");
    fs::write(&docker, "#!/bin/sh\n: > \"$DOCKER_CONTACT\"\nexit 1\n")?;
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755))?;
    let output = root.path().join("backup");
    let backup = output.to_str().expect("a UTF-8 path");
    let actions: [&[&str]; 3] = [
        &["run", "--output", backup],
        &["preflight", "--output", backup],
        &["restore", backup],
    ];

    let (_, module) = module_path!().split_once("::").expect("a test module");
    let owner = root.path().join("owner");
    let owner_config = owner.join(".gobby");
    fs::create_dir_all(&owner_config)?;
    let credential = owner_config.join("bootstrap.yaml");
    fs::write(&credential, "{}\n")?;
    fs::set_permissions(&credential, fs::Permissions::from_mode(0o600))?;
    let unproven = root.path().join("unproven");
    fs::create_dir(&unproven)?;
    for (action, after_admission) in [
        ("run", "the hub backup configuration could not be read"),
        (
            "preflight",
            "the hub backup configuration could not be read",
        ),
        ("restore", "GOBBY_DATABASE_URL must name the restore target"),
        (
            "missing-action",
            "Choose hub-backup run or hub-backup restore",
        ),
    ] {
        for (account, expected) in [(&unproven, UNPROVEN), (&owner, after_admission)] {
            let result = Command::new(std::env::current_exe()?)
                .args(["--exact", "--nocapture"])
                .arg(format!("{module}::callers_are_admitted_first"))
                .env(COPY, action)
                .env(ACCOUNT, account)
                .env_remove("GOBBY_DATABASE_URL")
                .env("PATH", root.path())
                .env("DOCKER_CONTACT", &contacted)
                .env("GOBBY_HOME", &home)
                .timeout(Duration::from_secs(10))
                .output()?;
            let stderr = String::from_utf8(result.stderr)?;
            assert_eq!(result.status.code(), Some(1), "{action}: {stderr}");
            assert!(stderr.contains(expected), "{action}: {stderr}");
        }
    }

    for action in actions {
        for marker in MARKERS {
            let mut command = Command::cargo_bin("gdaemon")?;
            for name in MARKERS {
                command.env_remove(name);
            }
            let result = command
                .arg("hub-backup")
                .args(action)
                .env(marker, "fixture-marker")
                .env("PATH", root.path())
                .env("DOCKER_CONTACT", &contacted)
                .env("GOBBY_HOME", &home)
                .env("GOBBY_DATABASE_URL", "postgresql://127.0.0.1:9/unused")
                .timeout(Duration::from_secs(10))
                .output()?;
            let stderr = String::from_utf8(result.stderr)?;
            assert_eq!(
                result.status.code(),
                Some(1),
                "{action:?} {marker}: {stderr}"
            );
            assert!(
                stderr.contains("spawned_agent_refused: spawned agents may not stop or start"),
                "{action:?} {marker}: {stderr}"
            );
            assert!(result.stdout.is_empty(), "{action:?} {marker}");
        }
    }
    assert!(!contacted.exists(), "a refused caller reached Docker");
    assert!(!output.exists(), "a refused caller created a backup");
    assert_eq!(
        fs::read_dir(&home)?.count(),
        0,
        "a refused caller wrote files"
    );
    Ok(())
}

#[test]
#[ignore = "starts and stops containers on the dedicated disposable backup stack"]
fn captures_disposable_rehearsal() -> anyhow::Result<()> {
    // test-quality: allow UNCONDITIONAL_SKIP -- selected explicitly for the disposable rehearsal
    let home = admitted_rehearsal_home("files")?;
    let output = home.join("native-backup");
    let line = Line::try_parse_from([
        OsStr::new("hub-backup"),
        OsStr::new("run"),
        OsStr::new("--output"),
        output.as_os_str(),
        OsStr::new("--json"),
    ])?;
    run_rehearsal_action(line, home.join("user"))
}

#[test]
#[ignore = "recreates the database on the dedicated disposable backup stack"]
fn restores_disposable_rehearsal() -> anyhow::Result<()> {
    // test-quality: allow UNCONDITIONAL_SKIP -- selected explicitly for the disposable rehearsal
    let home = admitted_rehearsal_home("restored-files")?;
    let backup = home.join("native-backup");
    ensure!(
        backup.is_dir() && backup.canonicalize()? == backup,
        "the native backup must be inside the rehearsal home"
    );
    let line = Line::try_parse_from([
        OsStr::new("hub-backup"),
        OsStr::new("restore"),
        backup.as_os_str(),
        OsStr::new("--clean"),
    ])?;
    run_rehearsal_action(line, home.join("user"))
}

fn admitted_rehearsal_home(files_directory: &str) -> anyhow::Result<PathBuf> {
    for name in ["GOBBY_TEST_PROTECT", "GOBBY_TEST_ALLOW_DOCKER"] {
        ensure!(
            std::env::var(name).as_deref().ok() == Some("1"),
            "{name}=1 is required"
        );
    }
    let home =
        PathBuf::from(std::env::var_os("GOBBY_HOME").context("rehearsal GOBBY_HOME is required")?);
    let profile_path =
        PathBuf::from(std::env::var_os(PROFILE_ENV).context("rehearsal profile is required")?);
    ensure!(
        home.is_absolute()
            && home.canonicalize()? == home
            && profile_path == home.join("rehearsal.json"),
        "the rehearsal profile must be in the resolved disposable home"
    );
    let bootstrap = home.join("bootstrap.yaml");
    let url = std::env::var("GOBBY_DATABASE_URL").context("rehearsal database URL is required")?;
    let bootstrap_url =
        gobby_core::bootstrap::postgres_database_url_from_bootstrap_file(&bootstrap)
            .map_err(|_| anyhow::anyhow!("the rehearsal bootstrap URL could not be read"))?;
    ensure!(
        bootstrap_url.as_deref() == Some(url.as_str()),
        "the rehearsal database URL must match the bootstrap URL"
    );
    let files_home = gobby_core::bootstrap::read_files_home_view_at(&bootstrap)
        .map_err(|_| anyhow::anyhow!("the rehearsal files home could not be read"))?
        .files_home;
    let expected_files = home.join(files_directory);
    ensure!(
        files_home.as_deref() == Some(expected_files.as_path())
            && expected_files.canonicalize()? == expected_files,
        "the files home must be the dedicated rehearsal fixture"
    );
    let runner = PostgresBackup::new(home.clone(), std::env::vars_os().collect());
    let (_, profile) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(runner.hub_backup_target(url))
        .map_err(anyhow::Error::msg)?;
    ensure!(
        profile.is_some(),
        "the product must admit the disposable profile"
    );
    Ok(home)
}

fn run_rehearsal_action(line: Line, account: PathBuf) -> anyhow::Result<()> {
    let result = run_admitted(line.options, |operation| {
        gobby_core::activation::refusal_for_test(operation, &account)
    });
    ensure!(result == 0, "the native rehearsal command failed");
    Ok(())
}

#[test]
#[ignore = "reads only from the dedicated disposable backup stack"]
fn preflight_leaves_live_claim_and_files_untouched() -> anyhow::Result<()> {
    // test-quality: allow UNCONDITIONAL_SKIP -- selected explicitly on the disposable rehearsal stack
    use gobby_core::pid_file::{Role, claim_pid_file};
    use gobby_test_support::full_daemon::pid_alive;

    const COPY: &str = "GOBBY_TEST_HUB_PREFLIGHT_COPY";
    if let Some(output) = std::env::var_os(COPY) {
        let home = PathBuf::from(std::env::var_os("GOBBY_HOME").context("private fixture home")?);
        let line = Line::try_parse_from([
            OsStr::new("hub-backup"),
            OsStr::new("preflight"),
            OsStr::new("--output"),
            output.as_os_str(),
        ])?;
        std::process::exit(run_admitted(line.options, |operation| {
            gobby_core::activation::refusal_for_test(operation, &home.join("user"))
        }));
    }

    let home = admitted_rehearsal_home("files")?;
    let pid_file = home.join("gobby.pid");
    let _daemon =
        claim_pid_file(&pid_file, Role::Daemon)?.context("hold disposable daemon claim")?;
    let record = fs::read(&pid_file)?;
    let entries = || -> anyhow::Result<std::collections::BTreeSet<std::ffi::OsString>> {
        fs::read_dir(&home)?
            .map(|item| Ok(item?.file_name()))
            .collect()
    };
    let before = entries()?;
    let output = home.join("preflight-must-not-create-me");
    let (_, module) = module_path!().split_once("::").expect("a test module");
    let mut ended = std::process::Command::new("/usr/bin/true").spawn()?;
    let ended_pid = ended.id();
    ended.wait()?;
    let ended_record = ended_pid.to_string().into_bytes();
    // This process holds the lock in every case. Only the PID record or the profile changes.
    for (record, valid_profile, refusal) in [
        (&ended_record, true, None),
        (
            &record,
            true,
            Some("rehearsal requires a daemonless private home"),
        ),
        (&record, false, Some("Error: ")),
    ] {
        fs::write(&pid_file, record)?;
        if refusal.is_none() {
            ensure!(!pid_alive(ended_pid), "the ended PID is in use again");
        }
        let mut child = Command::new(std::env::current_exe()?);
        child
            .args(["--exact", "--ignored", "--nocapture", "--test-threads=2"])
            .arg(format!(
                "{module}::preflight_leaves_live_claim_and_files_untouched"
            ))
            .env(COPY, &output);
        if !valid_profile {
            child.env(PROFILE_ENV, home.join("missing-rehearsal-profile.json"));
        }
        let result = child.timeout(Duration::from_secs(30)).output()?;
        let stdout = String::from_utf8(result.stdout)?;
        // The test runner prints its own banner. The one-shot contributes one JSON line.
        let reports: Vec<serde_json::Value> = stdout
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        if let Some(refusal) = refusal {
            assert_eq!(result.status.code(), Some(1));
            assert!(reports.is_empty());
            assert!(String::from_utf8(result.stderr)?.contains(refusal));
        } else {
            assert_eq!(result.status.code(), Some(0));
            assert_eq!(reports, [serde_json::json!({"mode": "rehearsal"})]);
        }
        assert_eq!(&fs::read(&pid_file)?, record);
        assert_eq!(entries()?, before);
        assert!(!output.exists());
    }
    Ok(())
}
