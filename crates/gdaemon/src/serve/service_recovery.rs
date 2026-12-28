//! Read-only manager proof for clearing a previous boot's service stop hold.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_core::child::{
    Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
    run_blocking,
};
use gobby_core::deployment::resolve_links;
use gobby_core::pid_file::{
    SERVICE_LAUNCH_ENV, SERVICE_NONCE_ENV, ServiceStopRecovery, UNSETTLED_SERVICE_STOP,
    recover_service_stop_hold_on_start,
};
use gobby_core::service_manager::{
    LAUNCHCTL, SYSTEMCTL, SYSTEMD_UNIT, launchd_target, local_systemd_runtime,
};

const QUERY_TIMEOUT: Duration = Duration::from_secs(15);
const QUERY_LIMIT: usize = 64 * 1024;

pub(super) fn recover_before_service_start(pid_file: &Path) -> io::Result<()> {
    if std::env::var_os(SERVICE_LAUNCH_ENV).as_deref() != Some(OsStr::new("1")) {
        return Ok(());
    }
    let recovery = recover_service_stop_hold_on_start(pid_file, |backend| {
        if !service_environment_matches(pid_file) {
            return Ok(false);
        }
        let pid = std::process::id();
        let deadline = Instant::now() + QUERY_TIMEOUT;
        match backend {
            "launchd" if cfg!(target_os = "macos") => prove_launchd_start(pid, deadline),
            "systemd" if cfg!(target_os = "linux") => prove_systemd_start(pid, deadline),
            _ => Ok(false),
        }
    });
    match recovery {
        Ok(ServiceStopRecovery::NoHold | ServiceStopRecovery::Cleared) => Ok(()),
        Ok(ServiceStopRecovery::Unsettled) => Err(io::Error::other(UNSETTLED_SERVICE_STOP)),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{UNSETTLED_SERVICE_STOP} {error}"),
        )),
    }
}

fn service_environment_matches(pid_file: &Path) -> bool {
    let Some(home) = pid_file
        .parent()
        .and_then(|parent| resolve_links(parent).ok())
    else {
        return false;
    };
    let Some(service_home) = std::env::var_os("GOBBY_HOME").map(PathBuf::from) else {
        return false;
    };
    let Some(nonce) = std::env::var_os(SERVICE_NONCE_ENV).map(PathBuf::from) else {
        return false;
    };
    // The manager has to identify this process as its own; the environment
    // then binds that process's service home and reservation to this lock.
    service_home.is_absolute()
        && resolve_links(&service_home).ok().as_ref() == Some(&home)
        && nonce.is_absolute()
        && nonce.file_name() == Some(OsStr::new("gobby.pid.service-nonce"))
        && nonce
            .parent()
            .and_then(|parent| resolve_links(parent).ok())
            .as_ref()
            == Some(&home)
}

fn prove_launchd_start(pid: u32, deadline: Instant) -> io::Result<bool> {
    let target = launchd_target();
    let output = query(LAUNCHCTL, &["print", &target], None, deadline)?;
    Ok(launchd_owns_pid(&output, &target, pid))
}

fn launchd_owns_pid(output: &str, target: &str, pid: u32) -> bool {
    let mut lines = output.lines().map(str::trim);
    let header = format!("{target} = {{");
    if lines.next() != Some(header.as_str()) {
        return false;
    }
    let mut depth = 1;
    let mut state = None;
    let mut owned_pid = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if depth == 0 {
            return false;
        }
        if line == "}" {
            depth -= 1;
        } else if line.ends_with(" = {") {
            depth += 1;
        } else if depth == 1 {
            if let Some(value) = line.strip_prefix("state = ") {
                if state.replace(value).is_some() {
                    return false;
                }
            } else if let Some(value) = line.strip_prefix("pid = ")
                && owned_pid.replace(value).is_some()
            {
                return false;
            }
        }
    }
    depth == 0 && state == Some("running") && owned_pid == Some(pid.to_string().as_str())
}

fn prove_systemd_start(pid: u32, deadline: Instant) -> io::Result<bool> {
    let (runtime, uid) = local_systemd_runtime(|name| std::env::var_os(name))?;
    let output = query(
        SYSTEMCTL,
        &[
            "--user",
            "show",
            "--property=Id,ActiveState,SubState,MainPID",
            SYSTEMD_UNIT,
        ],
        Some(&runtime),
        deadline,
    )?;
    let pid = pid.to_string();
    for (key, expected) in [
        ("Id=", SYSTEMD_UNIT),
        ("ActiveState=", "active"),
        ("SubState=", "running"),
        ("MainPID=", pid.as_str()),
    ] {
        let mut values = output.lines().filter_map(|line| line.strip_prefix(key));
        if values.next() != Some(expected) || values.next().is_some() {
            return Ok(false);
        }
    }
    gobby_core::service_manager::check_runtime_directory(&runtime, uid)?;
    let jobs = query(
        SYSTEMCTL,
        &[
            "--user",
            "list-jobs",
            "--no-pager",
            "--no-legend",
            SYSTEMD_UNIT,
        ],
        Some(&runtime),
        deadline,
    )?;
    Ok(jobs.trim().is_empty())
}

fn query(
    program: &str,
    args: &[&str],
    runtime: Option<&Path>,
    deadline: Instant,
) -> io::Result<String> {
    let mut env = ProviderEnvironment::from([(OsString::from("LC_ALL"), OsString::from("C"))]);
    if let Some(runtime) = runtime {
        env.insert("XDG_RUNTIME_DIR".into(), runtime.as_os_str().to_owned());
    }
    let spec = RunSpec {
        child: ChildSpec::new(program, "/").args(args.iter().copied()).env(
            ProviderEnvironment::new(),
            EnvPolicy::Clear {
                allow: &[],
                overlay: env,
            },
        ),
        stdin: None,
        stdout: Capture::Head(QUERY_LIMIT),
        stderr: Capture::Head(QUERY_LIMIT),
        leader_exit: LeaderExit::AwaitEof,
    };
    match run_blocking(spec, deadline) {
        RunOutcome::Exited {
            code: 0, capture, ..
        } if capture.io.is_none()
            && capture.stdout_total == capture.stdout.len() as u64
            && capture.stderr_total == capture.stderr.len() as u64 =>
        {
            String::from_utf8(capture.stdout).map_err(io::Error::other)
        }
        RunOutcome::TimedOut { .. } => Err(io::ErrorKind::TimedOut.into()),
        _ => Err(io::Error::other(
            "Could not verify the local service manager state.",
        )),
    }
}
