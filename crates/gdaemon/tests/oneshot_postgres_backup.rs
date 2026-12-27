//! `gdaemon postgres-backup`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use assert_cmd::Command;
use clap::Parser as _;
use gobby_daemon::oneshot::postgres_backup::{Options, run_admitted};

const MARKERS: [&str; 4] = [
    "GOBBY_AGENT_RUN_ID",
    "GOBBY_MANAGED_EXECUTION_ID",
    "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
    "GOBBY_AGENT_API_TOKEN",
];
const UNPROVEN: &str = "spawned_agent_refused: no spawn marker and no readable operator \
                        credential; daemon activation follows the configured owner";
/// Set in a copy of the test process: which admission its caller gets.
const COPY: &str = "GOBBY_FIXTURE_ADMISSION_COPY";

#[derive(clap::Parser)]
struct Line {
    #[command(flatten)]
    options: Options,
}

#[test]
fn callers_are_admitted_first() -> anyhow::Result<()> {
    if let Some(admission) = std::env::var_os(COPY) {
        let line = Line::try_parse_from(["postgres-backup", "backup"])?;
        let refusal = (admission == "unproven").then_some(UNPROVEN);
        std::process::exit(run_admitted(line.options, |_| refusal));
    }
    let root = tempfile::tempdir()?;
    let called = root.path().join("called");
    let docker = root.path().join("docker");
    fs::write(
        &docker,
        // No program but this one is on the PATH that the subcommand gets.
        format!("#!/bin/sh\n: > '{}'\n", called.display()),
    )?;
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755))?;
    Command::new(&docker)
        .env("PATH", root.path())
        .assert()
        .success();
    assert!(called.exists(), "a launched docker leaves its mark");
    fs::remove_file(&called)?;
    let home = root.path().join("home");
    fs::create_dir(&home)?;
    let output = root.path().join("out");
    let output = output.to_str().expect("a UTF-8 path");
    let source = root.path().to_str().expect("a UTF-8 path");
    let actions: [&[&str]; 3] = [
        &["backup"],
        &["backup", "--output", output],
        &["restore", source, "--clean", "--allow-unverified"],
    ];

    for action in actions {
        for marker in MARKERS {
            let mut command = Command::cargo_bin("gdaemon")?;
            for name in MARKERS {
                command.env_remove(name);
            }
            let result = command
                .arg("postgres-backup")
                .args(action)
                .env(marker, "fixture-marker")
                .env("PATH", root.path())
                .env("GOBBY_HOME", &home)
                // Admission itself must refuse, so the docker guard is off.
                .env("GOBBY_TEST_PROTECT", "0")
                .timeout(Duration::from_secs(30))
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

    // An unmarked caller without the operator credential. In production the account's real home
    // decides that, so the answer is given at the dispatch seam. A copy of this process asks, so
    // that a broken refusal finds only the fixture's home and docker. The admitted copy shows
    // what the refused one never reaches: the home without a bootstrap file.
    let (_, module) = module_path!().split_once("::").expect("a test module");
    for (admission, expected) in [
        ("unproven", UNPROVEN),
        ("admitted", "PostgreSQL bootstrap DSN is not configured"),
    ] {
        let result = Command::new(std::env::current_exe()?)
            .args(["--exact", "--nocapture"])
            .arg(format!("{module}::callers_are_admitted_first"))
            .env(COPY, admission)
            .env("PATH", root.path())
            .env("GOBBY_HOME", &home)
            .env("GOBBY_TEST_PROTECT", "0")
            .timeout(Duration::from_secs(30))
            .output()?;
        let stderr = String::from_utf8(result.stderr)?;
        assert_eq!(result.status.code(), Some(1), "{admission}: {stderr}");
        assert!(stderr.contains(expected), "{admission}: {stderr}");
        if admission == "unproven" {
            assert_eq!(
                fs::read_dir(&home)?.count(),
                0,
                "a refused caller wrote a file"
            );
        }
    }
    assert!(!called.exists(), "a refused caller reached docker");
    assert!(
        !root.path().join("out").exists(),
        "a refused caller made the output directory"
    );
    Ok(())
}

/// The account's real credential decides which refusal an unmarked caller gets: the hold where it
/// is readable, as for the operator, and admission's elsewhere.
///
/// Without the hold, each call would leave a trace and stop before it reaches a database: the
/// restore at the failing docker, and the backup at the directory that is in use.
#[test]
fn the_production_entry_is_held() -> anyhow::Result<()> {
    const HELD: &str = "Error: gdaemon postgres-backup is not active yet. Use Python's \
                        `gobby postgres backup` or `gobby postgres restore`.\n";
    let root = tempfile::tempdir()?;
    let called = root.path().join("called");
    let docker = root.path().join("docker");
    fs::write(
        &docker,
        format!("#!/bin/sh\n: > '{}'\nexit 1\n", called.display()),
    )?;
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755))?;
    let used = root.path().join("used");
    fs::create_dir(&used)?;
    fs::write(used.join("gobby.dump"), "a dump")?;
    let used = used.to_str().expect("a UTF-8 path");
    let actions: [&[&str]; 2] = [
        &["backup", "--output", used],
        &["restore", used, "--clean", "--allow-unverified"],
    ];
    let mut seen = Vec::new();
    for action in actions {
        let home = root.path().join(action[0]);
        fs::create_dir(&home)?;
        let bootstrap = home.join("bootstrap.yaml");
        fs::write(
            &bootstrap,
            "files_home: /srv/files\n\
             database_url: postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test\n",
        )?;
        fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;
        let mut command = Command::cargo_bin("gdaemon")?;
        for name in MARKERS {
            command.env_remove(name);
        }
        let result = command
            .arg("postgres-backup")
            .args(action)
            .env("PATH", root.path())
            .env("GOBBY_HOME", &home)
            .env("GOBBY_TEST_PROTECT", "1")
            .env("GOBBY_TEST_ALLOW_DOCKER", "1")
            .env_remove("GOBBY_HUB_REHEARSAL_PROFILE")
            .timeout(Duration::from_secs(30))
            .output()?;
        let stderr = String::from_utf8(result.stderr)?;
        assert_eq!(result.status.code(), Some(1), "{action:?}: {stderr}");
        assert!(result.stdout.is_empty(), "{action:?}");
        let refused = stderr == HELD || stderr.contains(UNPROVEN);
        let files = fs::read_dir(&home)?.count();
        seen.push((action[0], refused, files, called.exists(), stderr));
    }
    // Only the bootstrap file is in each home, so nothing claimed the daemon's lock there.
    assert!(
        seen.iter()
            .all(|(_, refused, files, called, _)| *refused && *files == 1 && !called),
        "action, refused, files in the home, docker called, stderr: {seen:#?}"
    );
    Ok(())
}
