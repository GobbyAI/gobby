use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};

use anyhow::Context;
use gobby_core::pid_file::{
    claim_pid_file, current_boot_id, encode_record, probe_daemon_lock, ProbeState, Role,
    SERVICE_NONCE_ENV,
};
use gobby_core::process_identity::process_birth_identity;
use serde_json::json;

use super::super::unit_text::UnitHome;
use super::{post_exit_disposition, Backend, CheckedDaemonIdentity, ServicePaths, UnitDisposition};

fn paths(home: &Path) -> ServicePaths {
    ServicePaths {
        home: home.to_path_buf(),
        config_home: None,
        gobby_home: home.join(".gobby"),
    }
}

fn publish_stopped(paths: &ServicePaths) -> anyhow::Result<CheckedDaemonIdentity> {
    fs::create_dir_all(&paths.gobby_home)?;
    let mut child = Command::new("/bin/cat")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let pid = child.id();
    let birth = process_birth_identity(pid).context("test holder birth not available");
    drop(child.stdin.take());
    anyhow::ensure!(child.wait()?.success(), "test holder did not exit normally");
    let stopped = CheckedDaemonIdentity {
        pid,
        boot_id: current_boot_id().into(),
        generation: "3".into(),
        birth_time_bits: birth?.created_at.to_bits(),
    };
    let lock = paths.gobby_home.join("gobby.pid.lock");
    fs::write(
        &lock,
        encode_record(&json!({
            "state": "daemon",
            "role": "daemon",
            "reservation": null,
            "pid": stopped.pid,
            "boot_id": stopped.boot_id,
            "birth_time_bits": stopped.birth_time_bits,
            "generation": 3,
        }))?,
    )?;
    fs::set_permissions(lock, fs::Permissions::from_mode(0o600))?;
    Ok(stopped)
}

fn absent(backend: Backend, args: &[&OsStr]) -> Output {
    let (stdout, stderr) = match backend {
        Backend::Launchd => {
            assert_eq!(args.first(), Some(&OsStr::new("print")));
            let target = args[1].to_str().expect("launchd target is UTF-8");
            let (domain, label) = target.rsplit_once('/').expect("launchd service target");
            let uid = domain.strip_prefix("gui/").expect("launchd GUI domain");
            (
                Vec::new(),
                format!("Bad request.\nCould not find service \"{label}\" in domain for user gui: {uid}\n")
                    .into_bytes(),
            )
        }
        Backend::Systemd => {
            let stdout = match (args[1].to_str(), args[2].to_str()) {
                (Some("show"), Some("--all")) => b"LoadState=not-found\n".to_vec(),
                (Some("show"), Some("--property=ActiveState")) => {
                    assert_eq!(
                        args,
                        [
                            "--user",
                            "show",
                            "--property=ActiveState",
                            "gobby-daemon.service"
                        ]
                        .map(OsStr::new)
                    );
                    b"ActiveState=inactive\n".to_vec()
                }
                (Some("list-jobs"), Some("--no-pager")) => {
                    assert_eq!(
                        args,
                        [
                            "--user",
                            "list-jobs",
                            "--no-pager",
                            "--no-legend",
                            "gobby-daemon.service"
                        ]
                        .map(OsStr::new)
                    );
                    Vec::new()
                }
                _ => panic!("unexpected systemd command"),
            };
            (stdout, Vec::new())
        }
    };
    Output {
        status: ExitStatus::from_raw(if matches!(backend, Backend::Launchd) {
            113 << 8
        } else {
            0
        }),
        stdout,
        stderr,
    }
}

#[test]
fn a_direct_exit_requires_manager_absence_under_the_checked_claim() -> anyhow::Result<()> {
    for backend in [Backend::Launchd, Backend::Systemd] {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let stopped = publish_stopped(&paths)?;
        let mut probes = Vec::new();
        assert_eq!(
            post_exit_disposition(&paths, backend, &stopped, &mut |_, args| {
                probes.push(probe_daemon_lock(&paths.pid_file())?);
                Ok(absent(backend, args))
            })?,
            UnitDisposition::Absent
        );
        let expected = match backend {
            Backend::Launchd => vec![ProbeState::Absent, ProbeState::Maintenance],
            Backend::Systemd => [[ProbeState::Absent; 3], [ProbeState::Maintenance; 3]].concat(),
        };
        assert_eq!(probes, expected);
    }
    Ok(())
}

#[test]
fn missing_unit_and_manager_io_errors_are_distinct() -> anyhow::Result<()> {
    for kind in [
        io::ErrorKind::NotFound,
        io::ErrorKind::TimedOut,
        io::ErrorKind::InvalidData,
    ] {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let stopped = publish_stopped(&paths)?;
        let mut attempts = 0;
        let error = post_exit_disposition(&paths, Backend::Systemd, &stopped, &mut |_, args| {
            assert_eq!(args.get(1), Some(&OsStr::new("show")));
            attempts += 1;
            Err(io::Error::new(kind, "fixture manager read failed"))
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(error.kind(), kind);
        assert_eq!(error.to_string(), "fixture manager read failed");
    }
    Ok(())
}

#[test]
fn a_loaded_unit_without_its_file_refuses_without_mutation() -> anyhow::Result<()> {
    for backend in [Backend::Launchd, Backend::Systemd] {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let stopped = publish_stopped(&paths)?;
        let mut attempts = 0;
        let error = post_exit_disposition(&paths, backend, &stopped, &mut |_, args| {
            attempts += 1;
            let stdout = match backend {
                Backend::Launchd => {
                    assert_eq!(args.first(), Some(&OsStr::new("print")));
                    format!(
                        "{} = {{\n  GOBBY_HOME => /another/home\n}}\n",
                        args[1].to_string_lossy()
                    )
                    .into_bytes()
                }
                Backend::Systemd => {
                    assert_eq!(args.get(1), Some(&OsStr::new("show")));
                    b"LoadState=loaded\nEnvironment=GOBBY_HOME=/another/home\n".to_vec()
                }
            };
            Ok(Output {
                status: ExitStatus::from_raw(0),
                stdout,
                stderr: Vec::new(),
            })
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            "the Gobby service belongs to another Gobby home"
        );
    }
    Ok(())
}

#[test]
fn a_relative_unit_home_or_a_foreign_nonce_is_an_invalid_value() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let paths = paths(home.path());
    let own = paths.gobby_home.to_string_lossy().into_owned();
    for (gobby_home, nonce) in [
        ("another/home", None),
        (own.as_str(), Some("/another/home/gobby.pid.service-nonce")),
    ] {
        let mut unit = UnitHome::default();
        unit.assignment("GOBBY_HOME", gobby_home.to_owned())?;
        if let Some(nonce) = nonce {
            unit.assignment(SERVICE_NONCE_ENV, nonce.to_owned())?;
        }
        let error = unit.pid_file(&paths).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            "A service path or environment value cannot be represented."
        );
    }
    Ok(())
}

#[test]
fn a_launchd_error_that_does_not_name_the_service_and_domain_refuses() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let paths = paths(home.path());
    let stopped = publish_stopped(&paths)?;
    let mut attempts = 0;
    let result = post_exit_disposition(&paths, Backend::Launchd, &stopped, &mut |_, args| {
        attempts += 1;
        let mut reply = absent(Backend::Launchd, args);
        reply.stderr = b"Could not find service in another domain\n".to_vec();
        Ok(reply)
    });
    assert_eq!(attempts, 1);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    Ok(())
}

#[test]
fn systemd_missing_configuration_can_still_have_a_live_service_or_job() -> anyhow::Result<()> {
    for (active, becomes_busy_under_claim) in [(true, false), (false, false), (true, true)] {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let stopped = publish_stopped(&paths)?;
        let mut calls = Vec::new();
        let outcome = post_exit_disposition(&paths, Backend::Systemd, &stopped, &mut |_, args| {
            let state = probe_daemon_lock(&paths.pid_file())?;
            calls.push((args[1].to_owned(), state));
            let busy = !becomes_busy_under_claim || state == ProbeState::Maintenance;
            let stdout = match (args[1].to_str(), args.get(2).and_then(|arg| arg.to_str())) {
                (Some("show"), Some("--all")) => b"LoadState=not-found\n".to_vec(),
                (Some("show"), Some("--property=ActiveState")) if busy && active => {
                    b"ActiveState=active\n".to_vec()
                }
                (Some("show"), Some("--property=ActiveState")) => {
                    b"ActiveState=inactive\n".to_vec()
                }
                (Some("list-jobs"), _) if busy => {
                    b"27 gobby-daemon.service start waiting\n".to_vec()
                }
                (Some("list-jobs"), _) => Vec::new(),
                _ => panic!("unexpected manager command"),
            };
            Ok(Output {
                status: ExitStatus::from_raw(0),
                stdout,
                stderr: Vec::new(),
            })
        });
        assert!(outcome
            .unwrap_err()
            .to_string()
            .contains("active or pending"));
        let last = calls.last().context("manager was queried")?;
        assert_eq!(last.0, if active { "show" } else { "list-jobs" });
        assert_eq!(
            last.1,
            if becomes_busy_under_claim {
                ProbeState::Maintenance
            } else {
                ProbeState::Absent
            }
        );
        assert_eq!(probe_daemon_lock(&paths.pid_file())?, ProbeState::Absent);
    }
    Ok(())
}

#[test]
fn systemd_requires_a_definitive_inactive_reply() -> anyhow::Result<()> {
    for (code, runtime_state) in [
        (0, "ActiveState=deactivating\n"),
        (0, ""),
        (1, "ActiveState=inactive\n"),
    ] {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let stopped = publish_stopped(&paths)?;
        let mut calls = 0;
        let outcome = post_exit_disposition(&paths, Backend::Systemd, &stopped, &mut |_, args| {
            calls += 1;
            let mut reply = absent(Backend::Systemd, args);
            if calls == 2 {
                assert_eq!(args[2], OsStr::new("--property=ActiveState"));
                reply.status = ExitStatus::from_raw(code << 8);
                reply.stdout = runtime_state.as_bytes().to_vec();
            }
            Ok(reply)
        });
        assert!(outcome
            .unwrap_err()
            .to_string()
            .contains("active or pending"));
        assert_eq!(calls, 2);
        assert_eq!(probe_daemon_lock(&paths.pid_file())?, ProbeState::Absent);
    }
    Ok(())
}

#[test]
fn replacement_during_manager_probe_cannot_pass_the_direct_exit_check() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let paths = paths(home.path());
    let stopped = publish_stopped(&paths)?;
    let mut replacement = None;
    let result = post_exit_disposition(&paths, Backend::Launchd, &stopped, &mut |_, args| {
        assert!(replacement.is_none(), "must refuse before probing again");
        replacement = claim_pid_file(&paths.pid_file(), Role::Daemon)?;
        assert!(
            replacement.is_some(),
            "replacement fixture must win the singleton"
        );
        Ok(absent(Backend::Launchd, args))
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert!(replacement.is_some());
    assert_eq!(probe_daemon_lock(&paths.pid_file())?, ProbeState::Daemon);
    Ok(())
}

#[test]
fn manager_absence_must_remain_proven_after_the_claim() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let paths = paths(home.path());
    let stopped = publish_stopped(&paths)?;
    let mut probes = 0;
    let error = post_exit_disposition(&paths, Backend::Launchd, &stopped, &mut |_, args| {
        probes += 1;
        let mut reply = absent(Backend::Launchd, args);
        if probes == 2 {
            // Do not interpret a malformed response as an affirmative absence report.
            reply.stderr.push(0xff);
        }
        Ok(reply)
    })
    .unwrap_err();
    assert_eq!(probes, 2);
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    Ok(())
}

#[tokio::test]
async fn an_installed_unit_uses_the_existing_service_stop_path() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let paths = paths(home.path());
    let stopped = publish_stopped(&paths)?;
    let backend = Backend::Systemd;
    let unit = paths.unit(backend);
    fs::create_dir_all(unit.parent().context("fixture unit directory")?)?;
    fs::write(
        &unit,
        super::super::unit_text::render(
            backend,
            &paths,
            &paths.gobby_home.join("bin/gdaemon"),
            OsStr::new("/usr/bin"),
        )?,
    )?;
    let result = post_exit_disposition(&paths, backend, &stopped, &mut |_, _| {
        panic!("an installed unit must use the established service stop path")
    });
    let installed = result?;
    assert_eq!(installed, UnitDisposition::Installed);
    assert_eq!(probe_daemon_lock(&paths.pid_file())?, ProbeState::Absent);
    let error = super::complete(installed, async || {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "manager unit disappeared",
        ))
    })
    .await
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert_eq!(error.to_string(), "manager unit disappeared");
    Ok(())
}
