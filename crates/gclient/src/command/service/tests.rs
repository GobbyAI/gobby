use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Output};

use gobby_core::pid_file::{
    claim_pid_file, probe_daemon_lock, reservation_is_live, ProbeState, Role,
};
use serde::Deserialize;
use tempfile::TempDir;

use super::{run_with, unit_text, Backend, ServicePaths};
use crate::command::operator_dispatch::OperatorContext;

struct Fixture {
    directory: TempDir,
    paths: ServicePaths,
    context: OperatorContext,
}

impl Fixture {
    fn new() -> io::Result<Self> {
        let directory = tempfile::tempdir()?;
        let home = directory.path().to_path_buf();
        let gobby_home = home.join(".gobby");
        let bin_dir = gobby_home.join("bin");
        fs::create_dir_all(&bin_dir)?;
        let daemon = bin_dir.join("gdaemon");
        fs::write(&daemon, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(daemon, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            directory,
            paths: ServicePaths {
                home: home.clone(),
                config_home: None,
                gobby_home: gobby_home.clone(),
            },
            context: OperatorContext {
                cwd: home,
                gobby_home,
                search_path: Some(bin_dir.clone().into_os_string()),
                bin_dir,
                session: None,
                daemon_url: None,
            },
        })
    }

    fn install_unit(&self, backend: Backend) -> io::Result<()> {
        let unit = self.paths.unit(backend);
        fs::create_dir_all(unit.parent().expect("fixture unit has a parent"))?;
        fs::write(unit, b"fixture unit")
    }
}

#[derive(Deserialize)]
struct Golden {
    name: String,
    invocation: Invocation,
    response: Response,
}

#[derive(Deserialize)]
struct Invocation {
    argv: Vec<String>,
}

#[derive(Deserialize)]
struct Response {
    exit: i32,
    stdout: String,
    stderr: String,
}

fn manager_output(code: i32) -> Output {
    Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: Vec::new(),
        stderr: Vec::new(),
    }
}

#[test]
fn goldens_replay() -> anyhow::Result<()> {
    let golden_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3");
    let mut replayed = 0;
    for entry in fs::read_dir(golden_root)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("cli_v1a_service_")
        {
            continue;
        }
        let golden: Golden = serde_json::from_slice(&fs::read(entry.path())?)?;
        let fixture = Fixture::new()?;
        if matches!(
            golden.name.as_str(),
            "cli_v1a_service_enable" | "cli_v1a_service_disable" | "cli_v1a_service_uninstall"
        ) {
            fixture.install_unit(Backend::Launchd)?;
        }
        let output = run_with(
            &golden.invocation.argv[1..],
            &fixture.context,
            &fixture.paths,
            Backend::Launchd,
            |_, arguments| {
                Ok(manager_output(i32::from(
                    arguments.first() == Some(&OsStr::new("print")),
                )))
            },
        );
        let expected = if golden.name == "cli_v1a_service_install" {
            // D9 fixture copy: native install names the distribution and drops the Python runtime.
            native_install_stdout()
        } else {
            golden.response.stdout
        };
        let stdout = output
            .stdout
            .replace(&*fixture.directory.path().to_string_lossy(), "@root:home@");
        assert_eq!(output.exit, golden.response.exit, "{}", golden.name);
        assert_eq!(stdout, expected, "{}", golden.name);
        assert_eq!(output.stderr, golden.response.stderr, "{}", golden.name);
        replayed += 1;
    }
    assert_eq!(replayed, 12);
    Ok(())
}

fn native_install_stdout() -> String {
    concat!(
        "Service installed (macos)\n",
        "  Mode: standalone\n",
        "  Logs: @root:home@/.gobby/logs\n",
        "  Plist: @root:home@/Library/LaunchAgents/com.gobby.daemon.plist\n",
        "\nThe daemon will now start automatically on boot.\n",
        "\nTo upgrade: gobby install && gobby service install\n",
        "\nNote: API keys from your shell profile are NOT available to the service.\n",
        "Set them in ~/.gobby/bootstrap.yaml or use `gobby secrets set` instead.\n",
    )
    .to_owned()
}

#[test]
fn units_run_gdaemon_only() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let daemon = fixture.context.bin_dir.join("gdaemon");
    for backend in [Backend::Launchd, Backend::Systemd] {
        let unit = unit_text::render(backend, &fixture.paths, &daemon, OsStr::new("/usr/bin"))?;
        assert!(unit.contains(&*daemon.to_string_lossy()));
        assert!(unit.contains("serve"));
        assert!(unit.contains("GOBBY_SERVICE_LAUNCH"));
        assert!(unit.contains("GOBBY_SERVICE_NONCE"));
        assert!(!unit.contains("GOBBY_BACKEND_COMMAND"));
        assert!(!unit.contains("python"));
    }
    Ok(())
}

#[test]
fn unit_values_are_quoted() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let paths = &fixture.paths;
    let daemon = paths.home.join("A&<\"' %n $USER").join("gdaemon");
    let plist = unit_text::render(Backend::Launchd, paths, &daemon, OsStr::new("/usr/bin"))?;
    assert!(plist.contains("A&amp;&lt;&quot;&apos; %n $USER/gdaemon"));
    assert!(unit_text::render(Backend::Systemd, paths, &daemon, OsStr::new("/usr/bin")).is_err());
    let daemon = paths.home.join("space %n $USER").join("gdaemon");
    let unit = unit_text::render(Backend::Systemd, paths, &daemon, OsStr::new("/usr/bin"))?;
    let command = unit
        .lines()
        .find(|line| line.starts_with("ExecStart="))
        .unwrap_or_default();
    assert!(command.starts_with("ExecStart=\":/"));
    assert!(command.ends_with("/space %%n $USER/gdaemon\" serve"));
    let newline = paths.home.join("bad\nExecStart=/elsewhere");
    let rendered = unit_text::render(Backend::Systemd, paths, &newline, OsStr::new("/usr/bin"));
    assert!(rendered.is_err() || !rendered?.lines().any(|line| line == "ExecStart=/elsewhere"));
    Ok(())
}

#[test]
fn a_failed_enable_releases_the_reservation() -> io::Result<()> {
    let fixture = Fixture::new()?;
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.install_unit(backend)?;
        let pid = fixture.paths.pid_file();
        let mut attempted = false;
        let output = run_with(
            &["enable".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, arguments| {
                if arguments
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("bootstrap" | "enable" | "start")))
                {
                    attempted = true;
                    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::LiveReservation);
                }
                Ok(manager_output(1))
            },
        );
        assert_ne!(output.exit, 0);
        assert!(attempted);
        assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Absent);
    }
    Ok(())
}

#[test]
fn a_live_daemon_is_left_alone() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    let direct = [
        vec!["install".to_owned(), "--verbose".to_owned()],
        vec!["uninstall".to_owned(), "--yes".to_owned()],
        vec!["disable".to_owned()],
    ];
    let live = claim_pid_file(&pid, Role::Daemon)?.expect("fixture daemon should claim the lock");
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.install_unit(backend)?;
        for args in &direct {
            let output = run_with(args, &fixture.context, &fixture.paths, backend, |_, _| {
                panic!("a live daemon must be left alone")
            });
            assert_ne!(output.exit, 0);
            assert!(output.stderr.contains("gobby stop"));
        }
        let output = run_with(
            &["enable".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, _| panic!("enable must leave the running daemon alone"),
        );
        assert_eq!(output.exit, 0);
    }
    drop(live);

    fs::write(
        fixture.paths.gobby_home.join("gobby.pid.lock"),
        b"invalid record",
    )?;
    for backend in [Backend::Launchd, Backend::Systemd] {
        for args in &direct {
            let output = run_with(args, &fixture.context, &fixture.paths, backend, |_, _| {
                panic!("a malformed record must refuse the service change")
            });
            assert_ne!(output.exit, 0);
            assert!(output.stderr.contains("gobby stop"));
        }
    }
    Ok(())
}

#[test]
fn no_daemon_starts_during_a_service_change() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.install_unit(backend)?;
        let mut stopped = false;
        let output = run_with(
            &["disable".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, args| {
                if args
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("bootout" | "disable" | "stop")))
                {
                    stopped = true;
                    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Maintenance);
                    assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
                }
                Ok(manager_output(0))
            },
        );
        assert_eq!(output.exit, 0);
        assert!(stopped);
        assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Absent);
    }
    Ok(())
}

#[test]
fn unit_paths_stay_in_the_test_home() -> io::Result<()> {
    let mut fixture = Fixture::new()?;
    let home = fixture.directory.path();
    assert_eq!(
        fixture.paths.unit(Backend::Launchd),
        home.join("Library/LaunchAgents/com.gobby.daemon.plist")
    );
    assert_eq!(
        fixture.paths.unit(Backend::Systemd),
        home.join(".config/systemd/user/gobby-daemon.service")
    );
    fixture.paths.config_home = Some(home.join("custom-config"));
    assert_eq!(
        fixture.paths.unit(Backend::Systemd),
        home.join("custom-config/systemd/user/gobby-daemon.service")
    );
    Ok(())
}

#[test]
fn reservation_expires_at_the_fractional_boundary() -> serde_json::Result<()> {
    let payload = serde_json::from_str(r#"{"issued_at":1800000000.0000067,"boot_id":"fixture"}"#)?;
    assert!(reservation_is_live(
        Some(&payload),
        1800000030.0000064,
        "fixture"
    ));
    assert!(!reservation_is_live(
        Some(&payload),
        1800000030.0000067,
        "fixture"
    ));
    Ok(())
}
