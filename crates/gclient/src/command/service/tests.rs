use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Output};

use gobby_core::pid_file::{
    cancel_service_reservation, claim_pid_file, convert_or_acquire_service_claim,
    probe_daemon_lock, reservation_is_live, reserve_service_start, ProbeState, Role,
};
use gobby_core::service_manager::{check_runtime_directory, systemd_runtime_dir};
use serde::Deserialize;
use tempfile::TempDir;

use super::manager_route::ManagerRoute;
use super::{
    admit, await_successor, check_loaded, check_unit, claim_stopped, control_with, execute, launch,
    publish_unit, run_with, stop_client::gated_stop_output, unit_text, Backend, Control,
    ServicePaths, StopDispatch, Verb, UNIT_HOME,
};
use crate::command::operator_dispatch::OperatorContext;

struct Fixture {
    directory: TempDir,
    paths: ServicePaths,
    context: OperatorContext,
}

#[test]
fn systemd_accepts_the_standard_user_manager_environment() -> io::Result<()> {
    let directory = systemd_runtime_dir(1234, |name| match name {
        "XDG_RUNTIME_DIR" => Some("/run/user/1234".into()),
        "DBUS_SESSION_BUS_ADDRESS" => Some("unix:path=/run/user/1234/bus".into()),
        _ => None,
    })?;
    assert_eq!(directory, Path::new("/run/user/1234"));
    Ok(())
}

#[test]
fn systemd_resolves_the_local_user_manager_with_no_environment() -> io::Result<()> {
    assert_eq!(
        systemd_runtime_dir(1234, |_| None)?,
        Path::new("/run/user/1234")
    );
    Ok(())
}

fn systemd_route_refusal(variable: &str, conflicting_value: &str) -> io::Error {
    let route = systemd_runtime_dir(1234, |name| {
        (name == variable).then(|| OsString::from(conflicting_value))
    });
    route.expect_err("the alternate manager route must refuse")
}

fn assert_safe_route_message(refusal: &io::Error, variable: &str, conflicting_value: &str) {
    let message = refusal.to_string();
    assert!(message.contains(variable));
    assert!(message.contains("unset"));
    assert!(!message.contains(conflicting_value));
}

#[test]
fn systemd_refuses_an_alternate_runtime_directory() {
    let refusal = systemd_route_refusal("XDG_RUNTIME_DIR", "/tmp/foreign-runtime");
    assert_eq!(refusal.kind(), io::ErrorKind::PermissionDenied);
    assert_safe_route_message(&refusal, "XDG_RUNTIME_DIR", "/tmp/foreign-runtime");
}

#[test]
fn systemd_refuses_an_alternate_session_bus() {
    let refusal = systemd_route_refusal("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/foreign-bus");
    assert_eq!(refusal.kind(), io::ErrorKind::PermissionDenied);
    assert_safe_route_message(
        &refusal,
        "DBUS_SESSION_BUS_ADDRESS",
        "unix:path=/tmp/foreign-bus",
    );
}

#[test]
fn systemd_refuses_forced_bus_routing() {
    for value in ["yes", "0", "false", ""] {
        let refusal = systemd_route_refusal("SYSTEMCTL_FORCE_BUS", value);
        assert_eq!(refusal.kind(), io::ErrorKind::PermissionDenied);
        assert!(refusal.to_string().contains("unset SYSTEMCTL_FORCE_BUS"));
        if !value.is_empty() {
            assert!(!refusal.to_string().contains(value));
        }
    }
}

#[test]
fn systemd_runtime_directory_requires_the_right_owner_type_and_mode() -> io::Result<()> {
    let fixture = tempfile::tempdir()?;
    let dir = fixture.path().join("runtime");
    fs::create_dir(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let uid = fs::symlink_metadata(&dir)?.uid();
    check_runtime_directory(&dir, uid)?;
    assert!(check_runtime_directory(&dir, uid ^ 1).is_err());
    let link = fixture.path().join("alias");
    symlink(&dir, &link)?;
    assert!(check_runtime_directory(&link, uid).is_err());
    let file = fixture.path().join("file");
    fs::write(&file, b"")?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700))?;
    assert!(check_runtime_directory(&file, uid).is_err());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o750))?;
    assert!(check_runtime_directory(&dir, uid).is_err());
    Ok(())
}

#[tokio::test]
async fn a_stop_client_execs_only_after_its_identity_is_published() -> io::Result<()> {
    let fixture = tempfile::tempdir()?;
    let submitted = fixture.path().join("submitted");
    let published = fixture.path().join("published");
    let args = [
        OsStr::new("-c"),
        OsStr::new("test -s \"$1\" && printf '%s' \"$$\" > \"$2\""),
        OsStr::new("fake-manager"),
        published.as_os_str(),
        submitted.as_os_str(),
    ];
    let output = gated_stop_output(
        &ManagerRoute::Launchd,
        Path::new("/bin/sh"),
        &args,
        |pid, birth| {
            assert!(!submitted.exists(), "the manager ran before publication");
            let live = gobby_core::process_identity::process_birth_identity(pid)
                .expect("the client is live before release");
            assert_eq!(birth, live.created_at.to_bits());
            let file = fs::File::create(&published)?;
            use std::io::Write;
            writeln!(&file, "{pid}")?;
            file.sync_all()
        },
    )
    .await
    .expect("a published client must execute the manager");
    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(&submitted)?,
        fs::read_to_string(&published)?.trim()
    );
    Ok(())
}

#[tokio::test]
async fn a_stop_client_cannot_submit_after_a_failed_hold_write_or_sync() -> io::Result<()> {
    let fixture = tempfile::tempdir()?;
    let submitted = fixture.path().join("submitted");
    let published = fixture.path().join("published");
    let args = [
        OsStr::new("-c"),
        OsStr::new("printf submitted > \"$1\""),
        OsStr::new("fake-manager"),
        submitted.as_os_str(),
    ];
    for fail_sync in [false, true] {
        let mut attempted = false;
        let failure = gated_stop_output(
            &ManagerRoute::Launchd,
            Path::new("/bin/sh"),
            &args,
            |_, _| {
                attempted = true;
                if fail_sync {
                    fs::write(&published, b"the test write succeeded")?;
                }
                Err(io::Error::other(if fail_sync {
                    "failed sync"
                } else {
                    "failed write"
                }))
            },
        )
        .await
        .expect_err("the manager must remain gated on a persistence error");
        assert!(attempted, "the stop runner did not attempt publication");
        assert_eq!(
            failure.to_string(),
            if fail_sync {
                "failed sync"
            } else {
                "failed write"
            }
        );
        assert!(!submitted.exists());
    }
    Ok(())
}

#[tokio::test]
async fn parent_death_before_release_cannot_submit_a_manager_request() -> io::Result<()> {
    const PHASE: &str = "GOBBY_TEST_STOP_CLIENT_CRASH_PHASE";
    const ROOT: &str = "GOBBY_TEST_STOP_CLIENT_CRASH_HOME";
    if let (Some(phase), Some(root)) = (std::env::var_os(PHASE), std::env::var_os(ROOT)) {
        let root = Path::new(&root);
        let submitted = root.join("submitted");
        let args = [
            OsStr::new("-c"),
            OsStr::new("printf submitted > \"$1\""),
            OsStr::new("fake-manager"),
            submitted.as_os_str(),
        ];
        gated_stop_output(
            &ManagerRoute::Launchd,
            Path::new("/bin/sh"),
            &args,
            |pid, birth| {
                fs::write(root.join("client-pid"), pid.to_string())?;
                if phase == "published" {
                    let file = fs::File::create(root.join("published"))?;
                    use std::io::Write;
                    writeln!(&file, "{pid} {birth}")?;
                    file.sync_all()?;
                }
                std::process::exit(42);
            },
        )
        .await?;
        return Err(io::Error::other("the fake parent never crashed"));
    }

    for phase in ["before-write", "published"] {
        let fixture = tempfile::tempdir()?;
        let child = Command::new(std::env::current_exe()?)
            .args(["--exact", "command::service::tests::parent_death_before_release_cannot_submit_a_manager_request"])
            .env(PHASE, phase)
            .env(ROOT, fixture.path())
            .output()?;
        assert_eq!(
            child.status.code(),
            Some(42),
            "the parent must die before releasing the client"
        );
        let pid = fs::read_to_string(fixture.path().join("client-pid"))?
            .parse()
            .map_err(io::Error::other)?;
        use gobby_core::process_identity::process_birth_identity;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut observations = tokio::time::interval(std::time::Duration::from_millis(10));
            while process_birth_identity(pid).is_some() {
                observations.tick().await;
            }
        })
        .await
        .map_err(io::Error::other)?;
        assert_eq!(
            fixture.path().join("published").exists(),
            phase == "published"
        );
        assert!(!fixture.path().join("submitted").exists());
    }
    Ok(())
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
                config_path: None,
                home: home.clone(),
                config_home: None,
                gobby_home: gobby_home.clone(),
            },
            context: OperatorContext {
                config_path: None,
                cwd: home,
                gobby_home,
                search_path: Some(bin_dir.clone().into_os_string()),
                bin_dir,
                session: None,
                daemon_url: None,
                cargo_target_dir: None,
            },
        })
    }

    fn install_unit(&self, backend: Backend) -> io::Result<()> {
        let unit = self.paths.unit(backend);
        fs::create_dir_all(unit.parent().expect("fixture unit has a parent"))?;
        let daemon = self.context.bin_dir.join("gdaemon");
        fs::write(
            unit,
            unit_text::render(backend, &self.paths, &daemon, OsStr::new("/usr/bin"))?,
        )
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

fn unloaded_job(args: &[&OsStr]) -> Option<Output> {
    if args.first() == Some(&OsStr::new("print")) {
        let mut output = manager_output(1);
        output.stderr = b"Could not find service".to_vec();
        return Some(output);
    }
    if args.get(1) == Some(&OsStr::new("show")) {
        if args.get(2) == Some(&OsStr::new("--property=ActiveState")) {
            let mut output = manager_output(0);
            output.stdout = b"ActiveState=inactive\n".to_vec();
            return Some(output);
        }
        let mut output = manager_output(1);
        output.stdout = b"LoadState=not-found\n".to_vec();
        return Some(output);
    }
    if args.get(1) == Some(&OsStr::new("list-jobs")) {
        return Some(manager_output(0));
    }
    None
}

fn fake_launch(
    pid: &Path,
    args: &[&OsStr],
    daemon: &mut Option<gobby_core::pid_file::PidFileClaim>,
) -> io::Result<Output> {
    if let Some(reply) = unloaded_job(args) {
        return Ok(reply);
    }
    if args.first() == Some(&OsStr::new("bootstrap")) || args.get(1) == Some(&OsStr::new("enable"))
    {
        let nonce = pid.with_extension("pid.service-nonce");
        *daemon = Some(convert_or_acquire_service_claim(pid, Some(&nonce))?);
    }
    Ok(manager_output(0))
}

fn loaded_launchd_job(paths: &ServicePaths, args: &[&OsStr]) -> Output {
    assert_eq!(args[0], OsStr::new("print"));
    let mut output = manager_output(0);
    output.stdout = format!(
        "{} = {{\n  state = running\n  GOBBY_HOME => {}\n  GOBBY_SERVICE_NONCE => {}\n}}\n",
        args[1].to_string_lossy(),
        paths.gobby_home.display(),
        paths
            .pid_file()
            .with_extension("pid.service-nonce")
            .display(),
    )
    .into_bytes();
    output
}

#[test]
fn a_service_of_another_home_is_left_alone() -> io::Result<()> {
    for backend in [Backend::Launchd, Backend::Systemd] {
        let mut fixture = Fixture::new()?;
        fixture.paths.gobby_home = fixture.directory.path().join("foreign");
        fs::create_dir(&fixture.paths.gobby_home)?;
        fixture.install_unit(backend)?;
        fixture.paths.gobby_home = fixture.context.gobby_home.clone();
        let unit = fixture.paths.unit(backend);
        let before = fs::read(&unit)?;
        for verb in [Verb::Install, Verb::Enable, Verb::Disable, Verb::Uninstall] {
            let response = execute(
                (verb, true),
                &fixture.context,
                &fixture.paths,
                (backend, StopDispatch::Fake),
                |_, _| panic!("foreign unit reached the manager"),
                || false,
                |_| false,
            );
            assert_eq!(response.stderr, format!("{UNIT_HOME}\n"));
        }
        assert_eq!(fs::read(&unit)?, before);
        assert!(!fixture.paths.pid_file().with_extension("pid.lock").exists());
    }
    Ok(())
}

#[test]
fn an_omitted_home_means_the_default_home() -> io::Result<()> {
    let mut fixture = Fixture::new()?;
    for (backend, text) in [
        (
            Backend::Launchd,
            "<plist version=\"1.0\"><dict></dict></plist>",
        ),
        (
            Backend::Systemd,
            "[Service]\nExecStart=/native/gdaemon serve\n",
        ),
    ] {
        let unit = fixture.paths.unit(backend);
        fs::create_dir_all(unit.parent().expect("unit parent"))?;
        fs::write(&unit, text)?;
        fixture.paths.gobby_home = fixture.context.gobby_home.clone();
        assert_eq!(
            check_unit(backend, &unit, &fixture.paths)?
                .expect("default unit should exist")
                .text,
            text
        );
        let mut stopped = false;
        let admitted = run_with(
            &["disable".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, args| {
                if let Some(reply) = unloaded_job(args) {
                    return Ok(reply);
                }
                stopped = args
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("disable" | "bootout")));
                Ok(manager_output(0))
            },
        );
        assert_eq!(admitted.exit, 0);
        assert!(stopped);
        fixture.paths.gobby_home = fixture.directory.path().join("custom");
        let response = run_with(
            &["disable".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, _| panic!("default unit reached manager with a custom home"),
        );
        assert_eq!(response.stderr, format!("{UNIT_HOME}\n"));
    }
    Ok(())
}

#[test]
fn an_unreadable_unit_refuses_without_manager_calls() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let backend = Backend::Launchd;
    let unit = fixture.paths.unit(backend);
    fs::create_dir_all(&unit)?;
    let response = run_with(
        &["install".to_owned()],
        &fixture.context,
        &fixture.paths,
        backend,
        |_, _| panic!("unreadable unit reached the manager"),
    );
    assert_eq!(response.stderr, format!("{UNIT_HOME}\n"));
    assert!(unit.is_dir());
    Ok(())
}

#[test]
fn an_ambiguous_home_refuses_without_manager_calls() -> io::Result<()> {
    let fixture = Fixture::new()?;
    for backend in [Backend::Launchd, Backend::Systemd] {
        let path = fixture.paths.unit(backend);
        let home = fixture.paths.gobby_home.display();
        let text = match backend {
            Backend::Launchd => {
                let entry = format!("<key>GOBBY_HOME</key><string>{home}</string>");
                format!(
                    "<plist version=\"1.0\"><dict><key>EnvironmentVariables</key><dict>{entry}{entry}</dict></dict></plist>"
                )
            }
            Backend::Systemd => {
                format!(
                    "[Service]\nEnvironment=\"GOBBY_HOME={home}\"\nEnvironment=\"GOBBY_HOME={home}\"\n"
                )
            }
        };
        fs::create_dir_all(path.parent().expect("unit parent"))?;
        fs::write(&path, &text)?;
        let response = run_with(
            &["install".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, _| panic!("ambiguous unit reached the manager"),
        );
        assert_eq!(response.stderr, format!("{UNIT_HOME}\n"));
        assert_eq!(fs::read_to_string(&path)?, text);
        assert!(!fixture.paths.pid_file().with_extension("pid.lock").exists());
    }
    Ok(())
}

#[test]
fn a_foreign_loaded_job_refuses_before_manager_mutation() -> io::Result<()> {
    let fixture = Fixture::new()?;
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.install_unit(backend)?;
        let unit = fixture.paths.unit(backend);
        let before = fs::read(&unit)?;
        let mut inspected = false;
        let response = execute(
            (Verb::Uninstall, true),
            &fixture.context,
            &fixture.paths,
            (backend, StopDispatch::Fake),
            |_, args| {
                assert!(!inspected);
                inspected = true;
                let mut output = manager_output(0);
                output.stdout = match backend {
                    Backend::Launchd => {
                        assert_eq!(args.first(), Some(&OsStr::new("print")));
                        format!(
                            "{} = {{\n environment = {{\n GOBBY_HOME => /foreign\n }}\n}}\n",
                            args[1].to_string_lossy()
                        )
                    }
                    Backend::Systemd => {
                        assert_eq!(args.get(1), Some(&OsStr::new("show")));
                        "LoadState=loaded\nEnvironment=GOBBY_HOME=/foreign\n".to_owned()
                    }
                }
                .into_bytes();
                Ok(output)
            },
            || false,
            |_| false,
        );
        assert!(inspected);
        assert_eq!(response.stderr, format!("{UNIT_HOME}\n"));
        assert_eq!(fs::read(&unit)?, before);
    }
    Ok(())
}

#[test]
fn a_unit_changed_before_the_claim_refuses_without_manager_calls() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let backend = Backend::Systemd;
    fixture.install_unit(backend)?;
    let unit = fixture.paths.unit(backend);
    let before = check_unit(backend, &unit, &fixture.paths)?.expect("unit should exist");
    fs::write(&unit, "[Service]\nExecStart=/other/gdaemon serve\n")?;
    let _guard = claim_stopped(&fixture.paths.pid_file()).map_err(io::Error::other)?;
    assert!(check_loaded(
        backend,
        &unit,
        &fixture.paths,
        Some(&before.text),
        &mut |_, _| { panic!("changed unit reached the manager") }
    )
    .is_err());
    Ok(())
}

#[test]
fn a_start_uses_the_installed_nonce_spelling() -> io::Result<()> {
    for backend in [Backend::Launchd, Backend::Systemd] {
        let mut fixture = Fixture::new()?;
        let alias = fixture.directory.path().join("alias");
        symlink(&fixture.paths.gobby_home, &alias)?;
        fixture.paths.gobby_home = alias.clone();
        fixture.install_unit(backend)?;
        fixture.paths.gobby_home = fixture.context.gobby_home.clone();
        let pid = fixture.paths.pid_file();
        let nonce = alias.join("gobby.pid.service-nonce");
        let mut daemon = None;
        let response = run_with(
            &["enable".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, args| {
                if let Some(reply) = unloaded_job(args) {
                    return Ok(reply);
                }
                let starts = match backend {
                    Backend::Launchd => args.first() == Some(&OsStr::new("bootstrap")),
                    Backend::Systemd => args.get(1) == Some(&OsStr::new("enable")),
                };
                if starts {
                    assert!(nonce.is_file());
                    daemon = Some(convert_or_acquire_service_claim(&pid, Some(&nonce))?);
                    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Daemon);
                    assert!(!nonce.exists());
                }
                Ok(manager_output(0))
            },
        );
        assert_eq!(response.exit, 0, "{}", response.stderr);
        assert!(daemon.is_some());
    }
    Ok(())
}

#[test]
fn another_loaded_nonce_spelling_refuses_the_start_before_mutation() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let alias = fixture.directory.path().join("alias");
    symlink(&fixture.paths.gobby_home, &alias)?;
    let nonce = alias.join("gobby.pid.service-nonce");
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.install_unit(backend)?;
        let response = run_with(
            &["enable".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, args| {
                let text = match backend {
                    Backend::Launchd => {
                        assert_eq!(args.first(), Some(&OsStr::new("print")));
                        format!(
                            "{} = {{\n environment = {{\n GOBBY_SERVICE_NONCE => {}\n }}\n}}\n",
                            args[1].to_string_lossy(),
                            nonce.display()
                        )
                    }
                    Backend::Systemd => {
                        assert_eq!(args.get(1), Some(&OsStr::new("show")));
                        format!(
                            "LoadState=loaded\nEnvironment=\"GOBBY_SERVICE_NONCE={}\"\n",
                            nonce.display()
                        )
                    }
                };
                let mut output = manager_output(0);
                output.stdout = text.into_bytes();
                Ok(output)
            },
        );
        assert_eq!(response.stderr, format!("{UNIT_HOME}\n"));
        assert!(!nonce.exists());
        assert_eq!(
            probe_daemon_lock(&fixture.paths.pid_file())?,
            ProbeState::Absent
        );
    }
    Ok(())
}

#[test]
fn service_stop_holds_the_same_singleton_through_an_alias() -> io::Result<()> {
    let mut fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    let alias = fixture.directory.path().join("alias");
    symlink(&fixture.paths.gobby_home, &alias)?;
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.paths.gobby_home = alias.clone();
        fixture.install_unit(backend)?;
        fixture.paths.gobby_home = fixture.context.gobby_home.clone();
        let mut stopped = false;
        control_with(
            Control::Stop,
            &fixture.paths,
            backend,
            |_, args| {
                let stopping = args
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("stop" | "bootout")));
                let stage = if stopped || stopping {
                    ProbeState::Transitioning
                } else {
                    ProbeState::Maintenance
                };
                assert_eq!(probe_daemon_lock(&pid)?, stage);
                assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
                if let Some(reply) = unloaded_job(args) {
                    return Ok(reply);
                }
                stopped |= stopping;
                Ok(manager_output(0))
            },
            |_| panic!("stop must not start a successor"),
        )?;
        assert!(stopped);
        assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Absent);
    }
    Ok(())
}

#[test]
fn a_service_stop_holds_the_singleton() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.install_unit(backend)?;
        let daemon = claim_pid_file(&pid, Role::Daemon)?.expect("replacement owns singleton");
        for operation in [Control::Stop, Control::Restart] {
            let error = control_with(
                operation,
                &fixture.paths,
                backend,
                |_, _| panic!("replacement daemon was exposed to manager"),
                |_| false,
            )
            .expect_err("replacement must win");
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        }
        drop(daemon);
        let error = control_with(
            Control::Stop,
            &fixture.paths,
            backend,
            |_, args| {
                assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
                if let Some(reply) = unloaded_job(args) {
                    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Maintenance);
                    return Ok(reply);
                }
                assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Transitioning);
                Err(io::Error::other("fixture manager failure"))
            },
            |_| false,
        )
        .expect_err("manager failure must reach the caller");
        assert!(error.to_string().contains("unsettled"));
        assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Transitioning);
        control_with(
            Control::Stop,
            &fixture.paths,
            backend,
            |_, args| Ok(unloaded_job(args).expect("recovery only inspects the manager")),
            |_| false,
        )?;
        assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Absent);
    }
    Ok(())
}

#[test]
fn an_unsettled_stop_refuses_every_start() -> io::Result<()> {
    for backend in [Backend::Launchd, Backend::Systemd] {
        let fixture = Fixture::new()?;
        fixture.install_unit(backend)?;
        let pid = fixture.paths.pid_file();
        let mut stop_sent = false;
        let error = control_with(
            Control::Stop,
            &fixture.paths,
            backend,
            |_, args| {
                if let Some(reply) = unloaded_job(args).filter(|_| !stop_sent) {
                    return Ok(reply);
                }
                stop_sent = true;
                Err(io::Error::from(io::ErrorKind::TimedOut))
            },
            |_| false,
        )
        .expect_err("an unconfirmed manager stop must fail");
        assert!(stop_sent);
        assert!(
            claim_pid_file(&pid, Role::Daemon)?.is_none(),
            "a direct start must remain fenced after the stop call returns"
        );
        assert!(reserve_service_start(&pid, "fixture").is_err());
        assert!(convert_or_acquire_service_claim(&pid, None).is_err());
        assert!(convert_or_acquire_service_claim(
            &pid,
            Some(&pid.with_extension("pid.service-nonce"))
        )
        .is_err());
        assert!(error.to_string().contains("incomplete"));
    }
    Ok(())
}

#[test]
fn a_hold_ends_only_with_settlement_and_identity() -> io::Result<()> {
    const CHILD_HOME: &str = "GOBBY_TEST_SERVICE_STOP_CHILD_HOME";
    const CHILD_SUBMITS: &str = "GOBBY_TEST_SERVICE_STOP_CHILD_SUBMITS";
    const INTERRUPTED: i32 = 78;
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        let home = std::path::PathBuf::from(home);
        let paths = ServicePaths {
            config_path: None,
            gobby_home: home.join(".gobby"),
            home,
            config_home: None,
        };
        control_with(
            Control::Stop,
            &paths,
            Backend::Launchd,
            |_, args| {
                if args.first() == Some(&OsStr::new("print")) {
                    return Ok(loaded_launchd_job(&paths, args));
                }
                assert_eq!(args.first(), Some(&OsStr::new("bootout")));
                if std::env::var_os(CHILD_SUBMITS).as_deref() == Some(OsStr::new("yes")) {
                    fs::write(paths.gobby_home.join("stop-submitted"), b"accepted")?;
                }
                std::process::exit(INTERRUPTED);
            },
            |_| false,
        )?;
        panic!("the child must reach the stop submission");
    }

    for submitted in [false, true] {
        let fixture = Fixture::new()?;
        fixture.install_unit(Backend::Launchd)?;
        let child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "command::service::tests::a_hold_ends_only_with_settlement_and_identity",
            ])
            .env(CHILD_HOME, &fixture.paths.home)
            .env(CHILD_SUBMITS, if submitted { "yes" } else { "no" })
            .output()?;
        assert_eq!(child.status.code(), Some(INTERRUPTED));
        assert_eq!(
            fixture.paths.gobby_home.join("stop-submitted").exists(),
            submitted
        );
        let pid = fixture.paths.pid_file();
        let lock = pid.with_extension("pid.lock");
        let before = fs::read(&lock)?;
        assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());

        let unsettled = control_with(
            Control::Stop,
            &fixture.paths,
            Backend::Launchd,
            |_, args| Ok(loaded_launchd_job(&fixture.paths, args)),
            |_| false,
        );
        assert!(unsettled.is_err());
        assert_eq!(fs::read(&lock)?, before);
        let unavailable = control_with(
            Control::Stop,
            &fixture.paths,
            Backend::Launchd,
            |_, args| {
                assert_eq!(args.first(), Some(&OsStr::new("print")));
                Err(io::Error::from(io::ErrorKind::ConnectionRefused))
            },
            |_| false,
        );
        assert!(unavailable.is_err());
        assert_eq!(fs::read(&lock)?, before);

        let mut settlement_checked = false;
        control_with(
            Control::Stop,
            &fixture.paths,
            Backend::Launchd,
            |_, args| {
                settlement_checked = true;
                Ok(unloaded_job(args).expect("recovery only inspects the manager"))
            },
            |_| false,
        )?;
        assert!(settlement_checked);
        assert!(claim_pid_file(&pid, Role::Daemon)?.is_some());
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_proven_reboot_ends_the_hold() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    let lock = pid.with_extension("pid.lock");
    let mut maintenance = claim_pid_file(&pid, Role::Maintenance)?.expect("maintenance");
    maintenance.begin_service_stop(Backend::Launchd.name(), None)?;
    drop(maintenance);

    let before = fs::read(&lock)?;
    let mut record = gobby_core::pid_file::decode_record(&before).expect("stop hold record");
    let reservation: serde_json::Value = serde_json::from_str(record["reservation"].get())?;
    let recorded = reservation["boot_session_id"]
        .as_str()
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .expect("a native stop hold must record the kernel boot session UUID");
    let earlier = uuid::Uuid::new_v4();
    assert_ne!(recorded, earlier);
    let mut reservation = reservation;
    reservation["boot_session_id"] = serde_json::json!(earlier.to_string());
    record.insert(
        "reservation".into(),
        serde_json::value::to_raw_value(&reservation)?,
    );
    let hold = gobby_core::pid_file::encode_record(&record)?;
    fs::write(&lock, &hold)?;

    assert_eq!(
        super::recover_stop_with(&pid, Backend::Launchd, || Ok(false))?,
        gobby_core::pid_file::ServiceStopRecovery::Unsettled
    );
    assert_eq!(fs::read(&lock)?, hold);
    assert_eq!(
        super::recover_stop_with(&pid, Backend::Launchd, || Ok(true))?,
        gobby_core::pid_file::ServiceStopRecovery::Cleared
    );
    assert!(claim_pid_file(&pid, Role::Daemon)?.is_some());
    Ok(())
}

#[test]
fn a_hold_names_the_command_that_clears_it() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    let lock = pid.with_extension("pid.lock");
    let mut maintenance = claim_pid_file(&pid, Role::Maintenance)?.expect("maintenance");
    maintenance.begin_service_stop(Backend::Launchd.name(), None)?;
    drop(maintenance);

    let before = fs::read(&lock)?;
    let nonce_path = pid.with_extension("pid.service-nonce");
    let Err(error) = convert_or_acquire_service_claim(&pid, Some(&nonce_path)) else {
        panic!("a service launch cannot consume an unsettled stop hold");
    };
    let message = error.to_string();
    assert!(message.contains("stop is unsettled"), "{message}");
    assert!(message.contains("`gobby stop`"), "{message}");
    assert_eq!(fs::read(&lock)?, before);

    assert_eq!(
        super::recover_stop_with(&pid, Backend::Launchd, || Ok(true))?,
        gobby_core::pid_file::ServiceStopRecovery::Cleared
    );
    assert!(convert_or_acquire_service_claim(&pid, Some(&nonce_path)).is_ok());
    Ok(())
}

#[test]
fn a_started_process_and_bad_records_keep_the_stop_hold() -> io::Result<()> {
    use gobby_core::pid_file::{current_boot_id, encode_record, CheckedDaemonIdentity};
    use gobby_core::process_identity::process_birth_identity;

    let fixture = Fixture::new()?;
    fixture.install_unit(Backend::Launchd)?;
    let pid_file = fixture.paths.pid_file();
    let lock = pid_file.with_extension("pid.lock");
    let pid = std::process::id();
    let birth = process_birth_identity(pid).expect("the fixture process has a birth identity");
    let stopped = CheckedDaemonIdentity {
        pid,
        boot_id: current_boot_id().into(),
        generation: "7".into(),
        birth_time_bits: birth.created_at.to_bits(),
    };
    let record = encode_record(&serde_json::json!({
        "version": 1,
        "state": "transitioning",
        "role": null,
        "generation": 8,
        "reservation": {
            "backend": "launchd",
            "nonce": "stop-not-settled-local",
            "nonce_path": pid_file.with_extension("pid.service-nonce"),
            "issued_at": 0.0,
            "boot_id": current_boot_id(),
            "age_bound_seconds": i64::MAX,
            "stopped": stopped,
        },
    }))?;
    fs::write(&lock, &record)?;

    let start_error = control_with(
        Control::Start,
        &fixture.paths,
        Backend::Launchd,
        |_, _| panic!("a held start must not reach the manager"),
        |_| false,
    )
    .expect_err("a start must refuse the unsettled stop");
    let diagnostic = start_error.to_string();
    assert!(diagnostic.contains("unsettled"));
    assert!(diagnostic.contains("gobby stop"));
    assert!(diagnostic.contains(&*lock.to_string_lossy()));

    let legacy = encode_record(&serde_json::json!({
        "state": "transitioning", "role": null, "generation": 8,
        "reservation": {"backend": "launchd", "nonce": "stop-not-settled", "stopped": null},
    }))?;
    fs::write(&lock, &legacy)?;
    let result = control_with(
        Control::Stop,
        &fixture.paths,
        Backend::Launchd,
        |_, _| panic!("unproved launchd routes cannot authorize a manager query"),
        |_| false,
    );
    let diagnostic = result
        .expect_err("legacy hold must stay fenced")
        .to_string();
    assert!(diagnostic.contains("manual operator recovery"));
    assert!(diagnostic.contains(&*lock.to_string_lossy()));
    assert_eq!(fs::read(&lock)?, legacy);
    fs::write(&lock, &record)?;

    let result = control_with(
        Control::Stop,
        &fixture.paths,
        Backend::Launchd,
        |_, args| Ok(unloaded_job(args).expect("recovery only inspects the manager")),
        |_| false,
    );
    assert!(result.is_err());
    assert_eq!(fs::read(&lock)?, record);

    let invalid = b"not a readable singleton record";
    fs::write(&lock, invalid)?;
    let result = control_with(
        Control::Stop,
        &fixture.paths,
        Backend::Launchd,
        |_, _| panic!("malformed singleton bytes cannot authorize manager work"),
        |_| false,
    );
    let diagnostic = result
        .expect_err("the malformed lock must prevent recovery")
        .to_string();
    assert!(diagnostic.contains("gobby stop"));
    assert!(diagnostic.contains(&*lock.to_string_lossy()));
    assert_eq!(fs::read(&lock)?, invalid);

    fs::remove_file(&lock)?;
    fs::create_dir(&lock)?;
    let result = control_with(
        Control::Stop,
        &fixture.paths,
        Backend::Launchd,
        |_, _| panic!("an unreadable singleton cannot authorize manager work"),
        |_| false,
    );
    let diagnostic = result
        .expect_err("the unreadable lock must prevent recovery")
        .to_string();
    assert!(diagnostic.contains("gobby stop"));
    assert!(diagnostic.contains(&*lock.to_string_lossy()));
    assert!(lock.is_dir());
    Ok(())
}

#[test]
fn readiness_belongs_to_the_issued_start() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    let issued = reserve_service_start(&pid, "fixture")?;
    let daemon = convert_or_acquire_service_claim(&pid, Some(&issued.nonce_path))?;

    assert!(launch(&pid, &issued, || Ok(()), await_successor).is_ok());
    drop(daemon);
    let cancelled = reserve_service_start(&pid, "fixture")?;
    cancel_service_reservation(&pid)?;
    assert!(launch(&pid, &cancelled, || Ok(()), await_successor).is_err());
    Ok(())
}

#[test]
fn a_daemon_without_a_service_ack_does_not_make_the_launch_ready() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    let issued = reserve_service_start(&pid, "fixture")?;
    cancel_service_reservation(&pid)?;
    let _daemon = claim_pid_file(&pid, Role::Daemon)?.expect("a direct start can take the lock");

    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Daemon);
    assert!(launch(&pid, &issued, || Ok(()), await_successor).is_err());
    Ok(())
}

#[test]
fn a_daemon_from_another_reservation_does_not_make_the_launch_ready() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    let issued = reserve_service_start(&pid, "fixture")?;
    cancel_service_reservation(&pid)?;
    let other = reserve_service_start(&pid, "fixture")?;
    let _daemon = convert_or_acquire_service_claim(&pid, Some(&other.nonce_path))?;

    assert!(
        issued.nonce != other.nonce,
        "fixture reservations must differ"
    );
    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Daemon);
    assert!(launch(&pid, &issued, || Ok(()), await_successor).is_err());
    Ok(())
}

#[test]
fn an_expired_reservation_ack_does_not_make_the_launch_ready() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    let mut issued = reserve_service_start(&pid, "fixture")?;
    let _daemon = convert_or_acquire_service_claim(&pid, Some(&issued.nonce_path))?;
    issued.issued_at -= 31.0;

    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Daemon);
    assert!(launch(&pid, &issued, || Ok(()), await_successor).is_err());
    Ok(())
}

#[test]
fn a_service_restart_hands_its_claim_to_the_start() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.install_unit(backend)?;
        let mut started = false;
        let mut stopping = false;
        let error = control_with(
            Control::Restart,
            &fixture.paths,
            backend,
            |_, args| {
                assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
                let is_start = args
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("bootstrap" | "start")));
                if is_start {
                    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::LiveReservation);
                    started = true;
                    return Ok(manager_output(1));
                }
                stopping |= args
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("bootout" | "stop")));
                let expected = if stopping {
                    ProbeState::Transitioning
                } else {
                    ProbeState::Maintenance
                };
                assert_eq!(probe_daemon_lock(&pid)?, expected);
                Ok(unloaded_job(args).unwrap_or_else(|| manager_output(0)))
            },
            |_| false,
        )
        .expect_err("failed manager start must reach caller");
        assert_eq!(
            error.to_string(),
            "The service manager did not start the daemon."
        );
        assert!(started);
        assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Absent);
    }
    Ok(())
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
        let pid = fixture.paths.pid_file();
        let mut daemon = None;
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
            |_, arguments| fake_launch(&pid, arguments, &mut daemon),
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
    let standalone = concat!(
        "Service installed (macos)\n",
        "  Mode: standalone\n",
        "  Logs: @root:home@/.gobby/logs\n",
        "  Plist: @root:home@/Library/LaunchAgents/com.gobby.daemon.plist\n",
        "\nThe daemon will now start automatically on boot.\n",
        "\nTo upgrade: gobby install && gobby service install\n",
        "\nNote: API keys from your shell profile are NOT available to the service.\n",
        "Set them in ~/.gobby/bootstrap.yaml or use `gobby secrets set` instead.\n",
    );
    if gobby_core::distribution::is_homebrew_distribution() {
        standalone
            .replace("Mode: standalone", "Mode: homebrew")
            .replace(
                "To upgrade: gobby install",
                "To upgrade: brew upgrade gobby",
            )
    } else {
        standalone.to_owned()
    }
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
fn verbose_install_reports_that_logging_follows_configuration() -> io::Result<()> {
    for backend in [Backend::Launchd, Backend::Systemd] {
        let fixture = Fixture::new()?;
        let install = |args: &[String]| {
            let pid = fixture.paths.pid_file();
            let mut daemon = None;
            run_with(
                args,
                &fixture.context,
                &fixture.paths,
                backend,
                |_, args| fake_launch(&pid, args, &mut daemon),
            )
        };
        let path = fixture.paths.unit(backend);
        let plain = install(&["install".to_owned()]);
        assert_eq!(plain.exit, 0);
        assert!(plain.stderr.is_empty());
        let plain_unit = fs::read_to_string(&path)?;
        cancel_service_reservation(&fixture.paths.pid_file())?;
        for option in ["-v", "--verbose"] {
            let response = install(&["install".to_owned(), option.to_owned()]);
            assert_eq!(response.exit, plain.exit);
            assert_eq!(response.stdout, plain.stdout);
            assert_eq!(
                response.stderr,
                "Service install -v/--verbose has no effect. Native daemon logging follows its configuration.\n"
            );
            assert_eq!(fs::read_to_string(&path)?, plain_unit);
            cancel_service_reservation(&fixture.paths.pid_file())?;
        }
        let daemon = claim_pid_file(&fixture.paths.pid_file(), Role::Daemon)?
            .expect("fixture daemon should claim the lock");
        let refused = run_with(
            &["install".to_owned(), "--verbose".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, _| panic!("live daemon must refuse install before manager dispatch"),
        );
        assert_eq!(refused.exit, 1);
        assert!(refused.stderr.contains("gobby stop"));
        assert!(!refused.stderr.contains("--verbose"));
        drop(daemon);
    }
    Ok(())
}

#[tokio::test]
async fn a_service_restart_leaves_a_different_config_to_the_direct_launcher() -> io::Result<()> {
    use super::selection::{checked_direct_restart, RestartRoute};
    use super::OperatorOutput;
    use crate::command::restart::host::dispatch_stop_start;
    use crate::command::stop;

    let mut fixture = Fixture::new()?;
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.paths.config_path = None;
        fixture.install_unit(backend)?;
        let unit = fixture.paths.unit(backend);
        let original = fs::read(&unit)?;
        let selected = fixture.paths.home.join("alternate bootstrap.yaml");
        fixture.paths.config_path = Some(selected.clone());

        let mut manager_calls = 0;
        let guarded = control_with(
            Control::Start,
            &fixture.paths,
            backend,
            |_, args| {
                manager_calls += 1;
                Ok(unloaded_job(args).unwrap_or_else(|| manager_output(0)))
            },
            |_| false,
        );
        assert!(
            guarded.is_err_and(|error| error.to_string().contains("configuration")),
            "a direct-start selection reached the installed service"
        );
        assert_eq!(manager_calls, 0);

        let initial = std::str::from_utf8(&original).expect("rendered unit is UTF-8");
        let route =
            checked_direct_restart(backend, &fixture.paths, &unit, initial, &mut |_, args| {
                if matches!(backend, Backend::Launchd) {
                    return Ok(loaded_launchd_job(&fixture.paths, args));
                }
                let mut output = manager_output(0);
                match args[1].to_str() {
                    Some("show") => {
                        output.stdout = b"LoadState=loaded\nEnvironment=\n".to_vec();
                    }
                    Some("is-active") => {}
                    _ => panic!("unexpected status call: {args:?}"),
                }
                Ok(output)
            })?;
        let RestartRoute::Direct { incumbent } = route else {
            panic!("expected direct restart");
        };
        let mut context = fixture.context.clone();
        context.config_path = Some(selected.clone());
        let settled = std::cell::Cell::new(false);
        let started = std::cell::Cell::new(false);
        let mut report = OperatorOutput::default();
        dispatch_stop_start(
            &context,
            incumbent,
            stop::Options {
                restart: true,
                ..Default::default()
            },
            false,
            &mut report,
            async |context, options| {
                assert_eq!(
                    context.bootstrap_path().as_ref(),
                    fixture.paths.gobby_home.join("bootstrap.yaml")
                );
                assert!(options.checked_only && options.restart);
                let mut stopped = false;
                control_with(
                    Control::Stop,
                    &fixture.paths,
                    backend,
                    |_, args| {
                        if args
                            .iter()
                            .any(|arg| matches!(arg.to_str(), Some("stop" | "bootout")))
                        {
                            stopped = true;
                            assert_eq!(
                                probe_daemon_lock(&fixture.paths.pid_file())?,
                                ProbeState::Transitioning
                            );
                        }
                        Ok(unloaded_job(args).unwrap_or_else(|| manager_output(0)))
                    },
                    |_| false,
                )
                .expect("fake manager settled the stop");
                assert!(stopped);
                settled.set(true);
                OperatorOutput::default()
            },
            async |_, context, after_own_stop| {
                assert!(settled.get() && after_own_stop);
                assert_eq!(context.bootstrap_path().as_ref(), selected);
                started.set(true);
                OperatorOutput::default()
            },
        )
        .await;
        assert_eq!(report.exit, 0);
        assert!(started.get());
        assert_eq!(
            probe_daemon_lock(&fixture.paths.pid_file())?,
            ProbeState::Absent
        );
        assert_eq!(fs::read(unit)?, original);
    }
    Ok(())
}

#[test]
fn installed_unit_records_only_the_selected_config() -> io::Result<()> {
    use gobby_core::bootstrap::BOOTSTRAP_PATH_ENV;

    let mut fixture = Fixture::new()?;
    let path = fixture.paths.home.join("another & %n.yaml");
    let daemon = fixture.paths.gobby_home.join("bin/gdaemon");
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.paths.config_path = None;
        let default = unit_text::render(backend, &fixture.paths, &daemon, OsStr::new("/usr/bin"))?;
        assert!(!default.contains(BOOTSTRAP_PATH_ENV));
        fixture.paths.config_path = Some(path.clone());
        let selected = unit_text::render(backend, &fixture.paths, &daemon, OsStr::new("/usr/bin"))?;
        match backend {
            Backend::Launchd => {
                assert!(selected.contains(&format!("<key>{BOOTSTRAP_PATH_ENV}</key>")));
                assert!(selected.contains("/another &amp; %n.yaml</string>"));
            }
            Backend::Systemd => {
                assert!(selected.contains(&format!("Environment=\"{BOOTSTRAP_PATH_ENV}=")));
                assert!(selected.contains("/another & %%n.yaml\""));
            }
        }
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
                if let Some(reply) = unloaded_job(arguments) {
                    return Ok(reply);
                }
                if arguments.first() == Some(&OsStr::new("bootout")) {
                    return Ok(manager_output(0));
                }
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
fn a_manager_that_accepts_but_starts_nothing_leaves_no_reservation() -> io::Result<()> {
    let fixture = Fixture::new()?;
    for backend in [Backend::Launchd, Backend::Systemd] {
        fixture.install_unit(backend)?;
        let mut started = false;
        let response = execute(
            (Verb::Enable, false),
            &fixture.context,
            &fixture.paths,
            (backend, StopDispatch::Fake),
            |_, args| {
                if let Some(reply) = unloaded_job(args) {
                    return Ok(reply);
                }
                if args
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("bootstrap" | "enable")))
                {
                    started = true;
                    assert_eq!(
                        probe_daemon_lock(&fixture.paths.pid_file())?,
                        ProbeState::LiveReservation
                    );
                }
                Ok(manager_output(0))
            },
            || false,
            |_| false,
        );
        assert!(started);
        assert_eq!(response.exit, 1);
        assert_eq!(
            probe_daemon_lock(&fixture.paths.pid_file())?,
            ProbeState::Absent
        );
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
        let missing = run_with(
            &["enable".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, _| panic!("an absent unit must leave the running daemon alone"),
        );
        assert_ne!(missing.exit, 0);
        assert!(missing.stderr.contains("Service is not installed"));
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
                if let Some(reply) = unloaded_job(args) {
                    let expected = if stopped {
                        ProbeState::Transitioning
                    } else {
                        ProbeState::Maintenance
                    };
                    assert_eq!(probe_daemon_lock(&pid)?, expected);
                    return Ok(reply);
                }
                if args
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("bootout" | "disable" | "stop")))
                {
                    stopped = true;
                    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Transitioning);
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

const SERVICE_LOOKUP_REFUSAL: &str =
    "a test reached the installed service: set GOBBY_TEST_PROTECT=1 or inject service paths";

/// Test builds never resolve the host's own unit. Every route to it calls this first.
pub(super) fn refuse_installed_service() {
    panic!("{SERVICE_LOOKUP_REFUSAL}");
}

#[test]
fn a_test_cannot_look_up_the_installed_service() -> anyhow::Result<()> {
    const CHILD: &str = "GOBBY_TEST_SERVICE_LOOKUP_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let context = Fixture::new()?.context;
        let installed = matches!(
            super::installed_for_start(&context)?,
            super::selection::StartRoute::Service
        );
        println!("lookup answered: {installed}");
        return Ok(());
    }
    // The child's home holds a fake unit, so even a missing guard finds only that one.
    let fixture = Fixture::new()?;
    let backend = Backend::host().expect("a supported service manager");
    fixture.install_unit(backend)?;
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "command::service::tests::a_test_cannot_look_up_the_installed_service",
            "--nocapture",
        ])
        .env_clear()
        .env("HOME", fixture.directory.path())
        .env(CHILD, "1")
        .output()?;
    let text = [child.stdout, child.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(!child.status.success(), "{text}");
    assert!(text.contains(SERVICE_LOOKUP_REFUSAL), "{text}");
    assert!(!text.contains("lookup answered"), "{text}");
    Ok(())
}

#[test]
fn a_spawned_agent_cannot_mutate_service() -> anyhow::Result<()> {
    const CHILD: &str = "GOBBY_TEST_SERVICE_SPAWNED_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let fixture = Fixture::new()?;
        for verb in [Verb::Install, Verb::Enable, Verb::Disable, Verb::Uninstall] {
            let Err(output) = admit(verb) else {
                panic!("spawned agent got service mutation admission");
            };
            assert_eq!(output.exit, 1);
            assert!(output.stderr.contains("spawned_agent_refused"));
        }
        assert!(!fixture.paths.pid_file().with_extension("pid.lock").exists());
        assert!(!fixture.paths.unit(Backend::Launchd).exists());
        assert!(!fixture.paths.unit(Backend::Systemd).exists());
        return Ok(());
    }
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "command::service::tests::a_spawned_agent_cannot_mutate_service",
        ])
        .env(CHILD, "1")
        .env("GOBBY_AGENT_RUN_ID", "fixture")
        .output()?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
    Ok(())
}

#[test]
fn install_keeps_competing_claims_out_until_start() -> io::Result<()> {
    for backend in [Backend::Launchd, Backend::Systemd] {
        let fixture = Fixture::new()?;
        let pid = fixture.paths.pid_file();
        let mut prepared = false;
        let mut started = false;
        let mut daemon = None;
        let output = run_with(
            &["install".to_owned()],
            &fixture.context,
            &fixture.paths,
            backend,
            |_, args| {
                let state = probe_daemon_lock(&pid)?;
                assert!(claim_pid_file(&pid, Role::Daemon)?.is_none());
                if let Some(reply) = unloaded_job(args) {
                    let expected = if prepared && matches!(backend, Backend::Launchd) {
                        ProbeState::Transitioning
                    } else {
                        ProbeState::Maintenance
                    };
                    assert_eq!(state, expected);
                    return Ok(reply);
                }
                if args
                    .iter()
                    .any(|arg| matches!(arg.to_str(), Some("bootout" | "daemon-reload")))
                {
                    let expected = if matches!(backend, Backend::Launchd) {
                        ProbeState::Transitioning
                    } else {
                        ProbeState::Maintenance
                    };
                    assert_eq!(state, expected);
                    prepared = true;
                } else {
                    assert_eq!(state, ProbeState::LiveReservation);
                    started = true;
                }
                fake_launch(&pid, args, &mut daemon)
            },
        );
        assert_eq!(output.exit, 0, "{}", output.stderr);
        assert!(prepared);
        assert!(started);
    }
    Ok(())
}

#[test]
fn lock_is_released_on_error_or_process_exit() -> io::Result<()> {
    const CRASH_PID: &str = "GOBBY_TEST_SERVICE_CRASH_PID";
    if let Some(pid) = std::env::var_os(CRASH_PID) {
        let _claim = claim_pid_file(Path::new(&pid), Role::Maintenance)?
            .expect("child should hold maintenance");
        std::process::exit(42);
    }
    let fixture = Fixture::new()?;
    let pid = fixture.paths.pid_file();
    fixture.install_unit(Backend::Launchd)?;
    let output = run_with(
        &["disable".to_owned()],
        &fixture.context,
        &fixture.paths,
        Backend::Launchd,
        |_, args| {
            if let Some(reply) = unloaded_job(args) {
                assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Maintenance);
                return Ok(reply);
            }
            assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Transitioning);
            Err(io::Error::other("fixture manager failure"))
        },
    );
    assert_eq!(output.exit, 1);
    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Transitioning);
    control_with(
        Control::Stop,
        &fixture.paths,
        Backend::Launchd,
        |_, args| Ok(unloaded_job(args).expect("recovery only inspects the manager")),
        |_| false,
    )?;
    assert_eq!(probe_daemon_lock(&pid)?, ProbeState::Absent);
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "command::service::tests::lock_is_released_on_error_or_process_exit",
        ])
        .env(CRASH_PID, &pid)
        .output()?;
    assert_eq!(child.status.code(), Some(42));
    assert!(claim_pid_file(&pid, Role::Daemon)?.is_some());
    Ok(())
}

#[test]
fn unit_publication_replaces_a_symlink_without_writing_through() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let target = fixture.directory.path().join("confidential");
    fs::write(
        &target,
        "secret=example-only\npostgresql://unrelated.invalid/example\n",
    )?;
    for backend in [Backend::Launchd, Backend::Systemd] {
        let unit = fixture.paths.unit(backend);
        fs::create_dir_all(unit.parent().expect("unit parent"))?;
        symlink(&target, &unit)?;
        let log_dir = fixture.paths.gobby_home.join("logs");
        let daemon = fixture.context.bin_dir.join("gdaemon");
        let text = unit_text::render(backend, &fixture.paths, &daemon, OsStr::new("/usr/bin"))?;
        publish_unit(&unit, &log_dir, &text)?;

        let metadata = fs::symlink_metadata(&unit)?;
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let installed = fs::read_to_string(&unit)?;
        assert_eq!(installed, text);
        assert!(!installed.contains("secret="));
        assert!(!installed.contains("postgresql://"));
        assert_eq!(
            fs::read_to_string(&target)?,
            "secret=example-only\npostgresql://unrelated.invalid/example\n"
        );
    }
    Ok(())
}

#[tokio::test]
async fn manager_uses_literal_arguments_and_captures_output() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let script = fixture.directory.path().join("fake-service-manager");
    fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$1\"\n")?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
    let literal = OsStr::new("unit $HOME; echo unused");
    let result = ManagerRoute::Launchd.output(&script, &[literal]).await?;
    assert!(result.status.success());
    assert_eq!(result.stdout, b"unit $HOME; echo unused\n");
    Ok(())
}

#[tokio::test]
async fn both_systemd_call_paths_pass_only_the_fixed_manager_environment() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
    let uid = fs::symlink_metadata(directory.path())?.uid();
    let route = ManagerRoute::Systemd {
        directory: directory.path().into(),
        uid,
    };
    let shell = Path::new("/bin/sh");
    let script = "test \"$XDG_RUNTIME_DIR\" = \"$1\" && test \"$LC_ALL\" = C && \
        test -z \"${DBUS_SESSION_BUS_ADDRESS+x}${SYSTEMCTL_FORCE_BUS+x}${HOME+x}${ENV+x}${BASH_ENV+x}\"";
    let args = [
        OsStr::new("-c"),
        OsStr::new(script),
        OsStr::new("fake-manager"),
        directory.path().as_os_str(),
    ];
    assert!(route.output(shell, &args).await?.status.success());
    assert!(gated_stop_output(&route, shell, &args, |_, _| Ok(()))
        .await?
        .status
        .success());

    let unverified = gated_stop_output(&route, shell, &args, |_, _| {
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o750))
    })
    .await
    .expect_err("the route must be checked again at release");
    assert_eq!(unverified.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        route.output(shell, &args).await.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        gated_stop_output(&route, shell, &args, |_, _| panic!(
            "route must be checked before spawn"
        ))
        .await
        .unwrap_err()
        .kind(),
        io::ErrorKind::PermissionDenied
    );
    Ok(())
}

fn local_stop_record(backend: Backend) -> io::Result<Vec<u8>> {
    gobby_core::pid_file::encode_record(&serde_json::json!({
        "state": "transitioning", "role": null, "generation": 8,
        "reservation": {"backend": backend.name(), "nonce": "stop-not-settled-local", "stopped": null},
    }))
}

#[test]
fn recovery_query_errors_preserve_the_hold_and_name_manual_recovery() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let backend = Backend::Launchd;
    fixture.install_unit(backend)?;
    let pid = fixture.paths.pid_file();
    let lock = pid.with_extension("pid.lock");
    let record = local_stop_record(backend)?;
    fs::write(&lock, &record)?;
    for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::TimedOut] {
        let error = super::recover_stop_with(&pid, backend, || Err(kind.into()))
            .expect_err("standalone recovery must report the manager query error");
        assert_eq!(error.kind(), kind);
        assert!(error.to_string().contains("manual operator recovery"));
        assert!(error.to_string().contains(&*lock.to_string_lossy()));
        assert_eq!(fs::read(&lock)?, record);

        let error = control_with(
            Control::Stop,
            &fixture.paths,
            backend,
            |_, args| {
                assert_eq!(args[0], "print");
                Err(kind.into())
            },
            |_| false,
        )
        .expect_err("managed stop must report the manager query error");
        assert_eq!(error.kind(), kind);
        assert!(error.to_string().contains("manual operator recovery"));
        assert!(error.to_string().contains(&*lock.to_string_lossy()));
        assert_eq!(fs::read(&lock)?, record);
    }
    Ok(())
}

#[test]
fn recovery_with_an_alternate_manager_route_leaves_the_hold_and_skips_queries() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let backend = Backend::Systemd;
    let pid = fixture.paths.pid_file();
    let lock = pid.with_extension("pid.lock");
    let record = local_stop_record(backend)?;
    fs::write(&lock, &record)?;
    let mut queries = 0;
    let error = super::recover_stop_with(&pid, backend, || {
        ManagerRoute::admit_with_env(backend, |name| {
            (name == "DBUS_SESSION_BUS_ADDRESS").then(|| "unix:path=/tmp/foreign-manager".into())
        })?;
        backend.stop_settled(&mut |_, _| {
            queries += 1;
            Ok(manager_output(0))
        })
    })
    .expect_err("an alternate route cannot settle a local hold");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("unset DBUS_SESSION_BUS_ADDRESS"));
    assert!(error.to_string().contains(&*lock.to_string_lossy()));
    assert_eq!(queries, 0);
    assert_eq!(fs::read(&lock)?, record);
    Ok(())
}

#[test]
fn a_reservation_expires_exactly() -> serde_json::Result<()> {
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
