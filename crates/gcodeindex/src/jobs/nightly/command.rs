use std::ffi::OsString;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use gobby_code::node::hub::job_reconcile::ReconcileGateway;
use gobby_core::child::{
    BASE_ENV_ALLOW, CancelSignal, Capture, Captured, ChildSpec, Cleanup, EnvPolicy, LeaderExit,
    ProviderEnvironment, RunOutcome, RunSpec, run,
};
use serde_json::Value;
use tokio::runtime::Handle;

use super::super::child::{STDERR_CAP, STDOUT_CAP, classify, deadline, final_error_block, redact};
use super::super::sync::{FailureKind, ProjectionFailure};

pub(super) const UNCONFIRMED_CHILD: &str = "gcode child cleanup could not be confirmed";

pub(super) struct ScopedGcode<'a> {
    runtime: &'a Handle,
    binary: &'a Path,
    root: &'a Path,
    env: &'a ProviderEnvironment,
    timeout: Duration,
    report_limit_bytes: usize,
    cancel: &'a CancelSignal,
    admission: Option<&'a dyn Fn() -> Result<(), String>>,
    cleanup_unconfirmed: bool,
}

impl<'a> ScopedGcode<'a> {
    pub(super) fn new(
        runtime: &'a Handle,
        binary: &'a Path,
        root: &'a Path,
        env: &'a ProviderEnvironment,
        timeout: Duration,
        report_limit_bytes: usize,
        cancel: &'a CancelSignal,
    ) -> Self {
        Self {
            runtime,
            binary,
            root,
            env,
            timeout,
            report_limit_bytes,
            cancel,
            admission: None,
            cleanup_unconfirmed: false,
        }
    }

    pub(super) fn with_admission(mut self, admission: &'a dyn Fn() -> Result<(), String>) -> Self {
        self.admission = Some(admission);
        self
    }

    pub(super) fn repair(&mut self) -> Result<(), ProjectionFailure> {
        // Repair needs only the exit status. Keep a bounded prefix for error classification.
        self.execute(
            project_args(&["repair"], self.root, Vec::new()),
            Capture::Head(STDOUT_CAP),
        )
        .map(drop)
    }

    fn execute(
        &mut self,
        args: Vec<OsString>,
        stdout: Capture,
    ) -> Result<Captured, ProjectionFailure> {
        if self.cleanup_unconfirmed {
            return Err(ProjectionFailure::new(
                FailureKind::Command,
                UNCONFIRMED_CHILD,
            ));
        }
        if let Some(admit) = self.admission {
            admit().map_err(|error| ProjectionFailure::new(FailureKind::Command, error))?;
        }
        let outcome = self.runtime.block_on(run_command(
            self.binary,
            self.root,
            self.env,
            self.timeout,
            self.cancel.clone(),
            args,
            stdout,
        ));
        self.result(outcome)
    }

    fn result(&mut self, outcome: RunOutcome) -> Result<Captured, ProjectionFailure> {
        self.cleanup_unconfirmed |= unconfirmed(&outcome);
        command_result(outcome, self.timeout)
    }

    pub(super) fn cleanup_unconfirmed(&self) -> bool {
        self.cleanup_unconfirmed
    }

    fn projection(&mut self, command: &[&str], flags: Vec<OsString>) -> Result<Value, String> {
        let args = project_args(command, self.root, flags);
        let capture = self
            .execute(args, Capture::Head(self.report_limit_bytes))
            .map_err(|error| error.to_string())?;
        if capture.stdout_total > self.report_limit_bytes as u64 {
            return Err(format!(
                "gcode reconciliation report exceeded {} bytes",
                self.report_limit_bytes
            ));
        }
        serde_json::from_slice(&capture.stdout)
            .map_err(|error| format!("invalid gcode JSON response: {error}"))
    }
}

impl ReconcileGateway for ScopedGcode<'_> {
    fn dry_run(&mut self) -> Result<Value, String> {
        self.projection(&["vector", "reconcile"], Vec::new())
    }

    fn full_index(&mut self) -> Result<(), String> {
        self.projection(&["index"], vec!["--skip-if-locked".into(), "--full".into()])
            .map(drop)
    }

    fn rebuild(&mut self) -> Result<(), String> {
        let output = self.projection(&["vector", "rebuild"], Vec::new())?;
        if output.get("success") == Some(&Value::Bool(true)) {
            Ok(())
        } else {
            Err("gcode vector rebuild did not report success".to_owned())
        }
    }

    fn apply(&mut self, expect_digest: &str, receipt_path: &Path) -> Result<Value, String> {
        self.projection(
            &["vector", "reconcile"],
            vec![
                "--apply".into(),
                "--expect-digest".into(),
                expect_digest.into(),
                "--receipt".into(),
                receipt_path.as_os_str().to_owned(),
            ],
        )
    }
}

#[cfg(all(test, unix))]
pub(super) async fn repair_project(
    binary: &Path,
    root: &Path,
    environment: &ProviderEnvironment,
    timeout: Duration,
    cancel: CancelSignal,
) -> Result<(), ProjectionFailure> {
    let outcome = run_command(
        binary,
        root,
        environment,
        timeout,
        cancel,
        project_args(&["repair"], root, Vec::new()),
        Capture::Head(STDOUT_CAP),
    )
    .await;
    command_result(outcome, timeout).map(drop)
}

fn project_args(command: &[&str], root: &Path, flags: Vec<OsString>) -> Vec<OsString> {
    command
        .iter()
        .copied()
        .map(OsString::from)
        .chain([
            "--project".into(),
            root.as_os_str().to_owned(),
            "--format".into(),
            "json".into(),
        ])
        .chain(flags)
        .collect()
}

async fn run_command(
    binary: &Path,
    root: &Path,
    env: &ProviderEnvironment,
    timeout: Duration,
    cancel: CancelSignal,
    args: Vec<OsString>,
    stdout: Capture,
) -> RunOutcome {
    let child = ChildSpec::new(binary.as_os_str(), root)
        .args(args)
        .env(std::env::vars_os().collect(), scoped_env(env));
    let spec = RunSpec {
        child,
        stdin: None,
        stdout,
        stderr: Capture::Tail(STDERR_CAP),
        leader_exit: LeaderExit::AwaitEof,
    };
    run(spec, deadline(timeout), cancel).await
}

fn scoped_env(overlay: &ProviderEnvironment) -> EnvPolicy<'static> {
    static ALLOW: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
        BASE_ENV_ALLOW
            .iter()
            .copied()
            .chain([
                "TMPDIR",
                "TMP",
                "TEMP",
                "LANG",
                "LC_ALL",
                "LC_CTYPE",
                "LC_MESSAGES",
                "TZ",
                "SSL_CERT_FILE",
                "SSL_CERT_DIR",
                "REQUESTS_CA_BUNDLE",
                "CURL_CA_BUNDLE",
                "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_RUNTIME_DIR",
                "XDG_STATE_HOME",
            ])
            .collect()
    });
    EnvPolicy::Clear {
        allow: &ALLOW,
        overlay: overlay.clone(),
    }
}

fn command_result(outcome: RunOutcome, timeout: Duration) -> Result<Captured, ProjectionFailure> {
    if unconfirmed(&outcome) {
        let kind = if matches!(outcome, RunOutcome::TimedOut { .. }) {
            FailureKind::Timeout
        } else {
            FailureKind::Command
        };
        return Err(ProjectionFailure::new(kind, UNCONFIRMED_CHILD));
    }
    let (code, capture) = match outcome {
        RunOutcome::Exited { code, capture, .. } => (code, capture),
        RunOutcome::Signaled {
            signal, capture, ..
        } => (-signal, capture),
        RunOutcome::TimedOut { capture, .. } => {
            let stderr = String::from_utf8_lossy(&capture.stderr);
            let tail = final_error_block(stderr.trim());
            return Err(ProjectionFailure::new(
                FailureKind::Timeout,
                redact(&format!(
                    "gcode timed out after {timeout:?}; stderr tail: {tail}"
                )),
            ));
        }
        RunOutcome::SpawnFailed(error) => {
            return Err(ProjectionFailure::new(
                FailureKind::Unavailable,
                redact(&format!("gcode could not run: {error}")),
            ));
        }
        RunOutcome::Cancelled { .. } | RunOutcome::StageUnmet { .. } => {
            return Err(ProjectionFailure::new(
                FailureKind::Command,
                "gcode was stopped before it finished",
            ));
        }
    };
    if code != 0 {
        return Err(classify(
            code,
            &String::from_utf8_lossy(&capture.stdout),
            &String::from_utf8_lossy(&capture.stderr),
        ));
    }
    if let Some(error) = capture.io {
        return Err(ProjectionFailure::new(
            FailureKind::Command,
            redact(&format!("gcode output was lost: {error}")),
        ));
    }
    Ok(capture)
}

fn unconfirmed(outcome: &RunOutcome) -> bool {
    match outcome {
        RunOutcome::Exited { cleanup, .. }
        | RunOutcome::Signaled { cleanup, .. }
        | RunOutcome::TimedOut { cleanup, .. }
        | RunOutcome::Cancelled { cleanup, .. }
        | RunOutcome::StageUnmet { cleanup, .. } => *cleanup == Cleanup::Unconfirmed,
        RunOutcome::SpawnFailed(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use gobby_core::child::{Captured, compose_env};

    use super::*;

    #[test]
    fn nightly_environment_keeps_certificate_locale_and_state_paths_but_uses_lease_credentials() {
        let inherited = [
            "TMPDIR",
            "TMP",
            "TEMP",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "LC_MESSAGES",
            "TZ",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_STATE_HOME",
        ];
        let mut snapshot: ProviderEnvironment = inherited
            .into_iter()
            .map(|key| (key.into(), "fixture".into()))
            .collect();
        snapshot.insert("DATABASE_URL".into(), "ambient credential".into());
        snapshot.insert("GOBBY_PROJECT_ID".into(), "ambient project".into());
        let lease = ProviderEnvironment::from([(
            OsString::from("GOBBY_PROJECT_ID"),
            OsString::from("granted project"),
        )]);

        let env = compose_env(&snapshot, &scoped_env(&lease));

        let missing: Vec<_> = inherited
            .into_iter()
            .filter(|key| {
                env.get(std::ffi::OsStr::new(key))
                    .is_none_or(|value| value != "fixture")
            })
            .collect();
        assert!(
            missing.is_empty(),
            "missing safe environment keys: {missing:?}"
        );
        assert!(!env.contains_key(std::ffi::OsStr::new("DATABASE_URL")));
        assert_eq!(
            env.get(std::ffi::OsStr::new("GOBBY_PROJECT_ID")),
            lease.get(std::ffi::OsStr::new("GOBBY_PROJECT_ID"))
        );
    }

    #[test]
    fn unconfirmed_exit_disables_further_commands_for_the_project() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let root = tempfile::tempdir().expect("root");
        let missing_binary = root.path().join("never-start-this-child");
        let env = ProviderEnvironment::new();
        let cancel = CancelSignal::new();
        let cases = [
            (
                RunOutcome::Exited {
                    code: 0,
                    capture: Captured::default(),
                    cleanup: Cleanup::Unconfirmed,
                },
                FailureKind::Command,
            ),
            (
                RunOutcome::TimedOut {
                    capture: Captured::default(),
                    cleanup: Cleanup::Unconfirmed,
                },
                FailureKind::Timeout,
            ),
            (
                RunOutcome::Cancelled {
                    capture: Captured::default(),
                    cleanup: Cleanup::Unconfirmed,
                },
                FailureKind::Command,
            ),
            (
                RunOutcome::Signaled {
                    signal: 9,
                    capture: Captured::default(),
                    cleanup: Cleanup::Unconfirmed,
                },
                FailureKind::Command,
            ),
        ];
        let mut mismatches = Vec::new();
        for (outcome, kind) in cases {
            let label = format!("{outcome:?}");
            let mut gcode = ScopedGcode::new(
                runtime.handle(),
                &missing_binary,
                root.path(),
                &env,
                Duration::from_secs(1),
                super::super::DEFAULT_REPORT_LIMIT_BYTES,
                &cancel,
            );
            let first = gcode
                .result(outcome)
                .expect_err("unconfirmed child exit fails");
            let retry = gcode.dry_run().expect_err("reconcile must refuse to spawn");
            if first.kind != kind
                || !first.detail.contains("could not be confirmed")
                || !retry.contains("could not be confirmed")
            {
                mismatches.push(format!("{label}: {first}; retry: {retry}"));
            }
        }

        assert!(
            mismatches.is_empty(),
            "unconfirmed child results: {mismatches:?}"
        );
    }
}
