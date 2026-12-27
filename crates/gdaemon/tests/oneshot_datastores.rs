//! `gdaemon datastores`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use clap::Parser as _;
use gobby_daemon::oneshot::datastores::{Options, run_admitted};

const MARKERS: [&str; 4] = [
    "GOBBY_AGENT_RUN_ID",
    "GOBBY_MANAGED_EXECUTION_ID",
    "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
    "GOBBY_AGENT_API_TOKEN",
];
const UNPROVEN: &str = "spawned_agent_refused: no spawn marker and no readable operator \
                        credential; daemon activation follows the configured owner";
/// Set in a copy of the test process: which admission its caller gets.
const COPY: &str = "GOBBY_FIXTURE_DATASTORES_ADMISSION";
/// Set in that copy: the index of its line in [`ACTIONS`].
const ACTION: &str = "GOBBY_FIXTURE_DATASTORES_ACTION";
const ACTIONS: [&[&str]; 3] = [
    &[
        "expose",
        "--assets",
        "assets",
        "--bind",
        "100.64.0.7",
        "--host",
        "hub.example.ts.net",
    ],
    &["rotate-password", "postgres"],
    &["rotate-password", "falkordb"],
];
/// Nothing listens on port 1, so an action that gets this far fails at once.
const BOOTSTRAP: &str = "hub_backend: postgres\n\
                         files_home: /srv/files\n\
                         database_url: postgresql://gobby:gobby@127.0.0.1:1/gobby\n";

#[derive(clap::Parser)]
struct Line {
    #[command(flatten)]
    options: Options,
}

/// `docker` and `tailscale` in `root`, the only programs on the subcommand's PATH. Each leaves
/// the file `called`.
fn programs(root: &Path) -> anyhow::Result<()> {
    let called = root.join("called");
    for name in ["docker", "tailscale"] {
        let program = root.join(name);
        fs::write(
            &program,
            format!("#!/bin/sh\n: > '{}'\nexit 1\n", called.display()),
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
        Command::new(&program).env("PATH", root).assert().code(1);
        assert!(called.exists(), "a launched {name} leaves its mark");
        fs::remove_file(&called)?;
    }
    Ok(())
}

fn home(path: &Path) -> anyhow::Result<()> {
    fs::create_dir(path)?;
    let bootstrap = path.join("bootstrap.yaml");
    fs::write(&bootstrap, BOOTSTRAP)?;
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// The bootstrap file is unchanged, and nothing else is in the home, such as a lock.
fn untouched(home: &Path) -> anyhow::Result<bool> {
    let same = fs::read_to_string(home.join("bootstrap.yaml"))? == BOOTSTRAP;
    Ok(same && fs::read_dir(home)?.count() == 1)
}

#[test]
fn callers_are_admitted_first() -> anyhow::Result<()> {
    if let Some(admission) = std::env::var_os(COPY) {
        let action: usize = std::env::var(ACTION)?.parse()?;
        let line = std::iter::once(&"datastores").chain(ACTIONS[action]);
        let line = Line::try_parse_from(line)?;
        let refusal = (admission == "unproven").then_some(UNPROVEN);
        std::process::exit(run_admitted(line.options, |_| refusal));
    }
    let root = tempfile::tempdir()?;
    programs(root.path())?;
    let called = root.path().join("called");
    let gobby_home = root.path().join("home");
    home(&gobby_home)?;

    for action in ACTIONS {
        for marker in MARKERS {
            let mut command = Command::cargo_bin("gdaemon")?;
            for name in MARKERS {
                command.env_remove(name);
            }
            let result = command
                .arg("datastores")
                .args(action)
                .env(marker, "fixture-marker")
                .env("PATH", root.path())
                .env("GOBBY_HOME", &gobby_home)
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
            assert!(untouched(&gobby_home)?, "{action:?} {marker}");
        }
    }

    // An unmarked caller without the operator credential. In production the account's real home
    // decides that, so the answer is given at the dispatch seam. A copy of this process asks, so
    // that a broken refusal finds only the fixture's home and programs. The admitted copy shows
    // how far a caller gets whom nobody refuses.
    let (_, module) = module_path!().split_once("::").expect("a test module");
    let admitted = [
        "--bind must be loopback or a concrete IPv4 address assigned to local Tailscale",
        "phase=alter PostgreSQL password rotation failed: ",
        "FalkorDB password rotation failed: ",
    ];
    for (index, admitted) in admitted.into_iter().enumerate() {
        for (admission, expected) in [("unproven", UNPROVEN), ("admitted", admitted)] {
            let result = Command::new(std::env::current_exe()?)
                .args(["--exact", "--nocapture"])
                .arg(format!("{module}::callers_are_admitted_first"))
                .env(COPY, admission)
                .env(ACTION, index.to_string())
                .env("PATH", root.path())
                .env("GOBBY_HOME", &gobby_home)
                .env("GOBBY_TEST_PROTECT", "0")
                .timeout(Duration::from_secs(60))
                .output()?;
            let stderr = String::from_utf8(result.stderr)?;
            assert_eq!(
                result.status.code(),
                Some(1),
                "{index} {admission}: {stderr}"
            );
            assert!(stderr.contains(expected), "{index} {admission}: {stderr}");
            if admission == "unproven" {
                assert!(untouched(&gobby_home)?, "{index}: a refused caller wrote");
                assert!(!called.exists(), "{index}: a refused caller ran a program");
            }
        }
        // The admitted copy may have written; the next line starts from a fresh home.
        let _ = fs::remove_file(&called);
        fs::remove_dir_all(&gobby_home)?;
        home(&gobby_home)?;
    }
    Ok(())
}

#[test]
fn the_production_entry_is_held() -> anyhow::Result<()> {
    const HELD: &str = "Error: gdaemon datastores is not active yet. Use Python's \
                        `gobby datastores`.\n";
    let root = tempfile::tempdir()?;
    programs(root.path())?;
    let mut seen = Vec::new();
    for (index, action) in ACTIONS.into_iter().enumerate() {
        let gobby_home = root.path().join(format!("home-{index}"));
        home(&gobby_home)?;
        let mut command = Command::cargo_bin("gdaemon")?;
        for name in MARKERS {
            command.env_remove(name);
        }
        let result = command
            .arg("datastores")
            .args(action)
            .env("PATH", root.path())
            .env("GOBBY_HOME", &gobby_home)
            .env("GOBBY_TEST_PROTECT", "1")
            .timeout(Duration::from_secs(60))
            .output()?;
        let stderr = String::from_utf8(result.stderr)?;
        // Without the operator credential on the machine that runs this, admission answers.
        let refused = stderr == HELD || stderr.contains(UNPROVEN);
        let quiet = result.stdout.is_empty() && result.status.code() == Some(1);
        seen.push((index, refused && quiet, untouched(&gobby_home)?, stderr));
    }
    assert!(
        seen.iter()
            .all(|(_, refused, untouched, _)| *refused && *untouched),
        "action, refused, home untouched, stderr: {seen:#?}"
    );
    assert!(
        !root.path().join("called").exists(),
        "a held entry ran a program"
    );
    Ok(())
}
