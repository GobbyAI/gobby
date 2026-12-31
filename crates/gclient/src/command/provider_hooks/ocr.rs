use std::ffi::OsStr;
use std::fs::FileTimes;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, ensure, Context, Result};
use gobby_core::child::{
    resolve_executable, run_blocking, Capture, ChildSpec, Cleanup, EnvPolicy, LeaderExit,
    LookupMode, RunOutcome, RunSpec,
};
use gobby_core::dependencies::{ocr_dependency_status, DependencyOptions, DependencyState};
use gobby_core::files_home::held_folder::HeldFolder;
use gobby_core::version_pins::{OCR_PACKAGE, OCR_VERSION};

use super::{failure, OperatorContext, OperatorOutput};

const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const UPDATE_STAMP_EPOCH: Duration = Duration::from_secs(4_102_444_800);

pub(super) async fn install(context: &OperatorContext, count: usize) -> OperatorOutput {
    let options = DependencyOptions {
        gobby_home: context.gobby_home.clone(),
        search_path: context.search_path.clone().unwrap_or_default(),
        managed_services: false,
        srt: None,
        include_ocr: true,
        deadline: None,
    };
    let cwd = context.cwd.clone();
    match tokio::task::spawn_blocking(move || {
        for _ in 0..count {
            install_pinned(&options, &cwd)?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    {
        Ok(Ok(())) => OperatorOutput {
            stdout: "OCR CLI component complete.\n".repeat(count),
            ..OperatorOutput::default()
        },
        Ok(Err(error)) => failure(&format!("Error: Failed to install OCR CLI: {error:#}")),
        Err(_) => failure("Error: OCR CLI installation stopped."),
    }
}

fn install_pinned(options: &DependencyOptions, cwd: &Path) -> Result<()> {
    let verified = |status: &gobby_core::dependencies::DependencyStatus| {
        status.state == DependencyState::Healthy && status.path.is_some()
    };
    if !verified(&ocr_dependency_status(options)) {
        let npm_name = if cfg!(windows) { "npm.cmd" } else { "npm" };
        let npm = resolve_executable(
            OsStr::new(npm_name),
            cwd,
            Some(&options.search_path),
            LookupMode::AbsolutePathOnly,
        )
        .context("npm is required to install the pinned OCR CLI")?;
        let pinned_package = format!("{OCR_PACKAGE}@{OCR_VERSION}");
        run_npm(
            &npm,
            cwd,
            ["install", "-g", "--ignore-scripts", &pinned_package],
        )
        .context("npm failed to install OCR")?;

        let status = ocr_dependency_status(options);
        if !verified(&status) {
            let _ = run_npm(&npm, cwd, ["uninstall", "-g", OCR_PACKAGE]);
            bail!(status
                .error
                .unwrap_or_else(|| "npm installed an unverified OCR CLI".to_owned()));
        }
    }
    defer_self_update().context("could not stop OCR from updating itself off the pin")
}

fn run_npm<'a>(npm: &OsStr, cwd: &Path, args: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let child = ChildSpec::new(npm, cwd)
        .args(args)
        .batch_file(cfg!(windows))
        .env(
            std::env::vars_os().collect(),
            EnvPolicy::Inherit {
                remove: &[],
                overlay: [("npm_config_ignore_scripts".into(), "true".into())].into(),
            },
        );
    let spec = RunSpec {
        child,
        stdin: None,
        stdout: Capture::Head(0),
        stderr: Capture::Head(0),
        leader_exit: LeaderExit::AwaitEof,
    };
    match run_blocking(spec, Instant::now() + INSTALL_TIMEOUT) {
        RunOutcome::Exited { code, cleanup, .. } => {
            ensure!(
                cleanup == Cleanup::Confirmed,
                "npm child cleanup was not confirmed"
            );
            ensure!(code == 0, "npm exited with status {code}");
            Ok(())
        }
        RunOutcome::TimedOut { .. } => bail!("npm timed out"),
        RunOutcome::SpawnFailed(error) => Err(error.into()),
        _ => bail!("npm stopped before completing"),
    }
}

fn defer_self_update() -> Result<()> {
    let home = std::env::home_dir().context("cannot determine the user home directory")?;
    let directory_name = OsStr::new(".opencodereview");
    let directory = HeldFolder::hold(&home)?.create_folder(directory_name)?;
    let stamp = OsStr::new("last-update-check");
    let staged_name = format!(".last-update-check-{}", uuid::Uuid::new_v4());
    let staged = OsStr::new(&staged_name);
    let file = directory.create(staged)?;
    // OCR bases its update interval on this file's timestamp. Set it before
    // publishing the stamp so an interrupted write cannot leave a fresh stamp.
    let timestamp = SystemTime::UNIX_EPOCH + UPDATE_STAMP_EPOCH;
    let times = FileTimes::new()
        .set_accessed(timestamp)
        .set_modified(timestamp);
    let result = file.set_times(times);
    drop(file);
    let result = result.map_err(Into::into).and_then(|()| {
        let current = HeldFolder::hold(&home)?.folder(directory_name)?;
        directory.replace_staged_file(&current, staged, stamp)
    });
    if result.is_err() {
        let _ = directory.remove(staged);
    }
    result?;
    Ok(())
}
