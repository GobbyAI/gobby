use std::cell::RefCell;
use std::ffi::OsString;
use std::process::Command;

use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::OperatorOutput;
use crate::command::operator_dispatch::OperatorContext;
use crate::command::protected_runs::{clear_proved_runs, tests::serve};

const URL: &str = "postgresql://fixture:synthetic-secret@127.0.0.1:9/fixture";
const DATABASE_ENV: &str = "GOBBY_DATABASE_URL";
const HELD: &str = "gdaemon hub-backup is not active yet. Use Python's hub-backup command.";

// RED bridge to the existing public verb. GREEN supplies the Host seam and
// replaces this bridge with the verb's injectable entry point.
#[expect(
    dead_code,
    reason = "the RED bridge calls the current public verb before Host is wired"
)]
trait Host {
    fn variable(&self, name: &str) -> Option<OsString>;
    fn admission(&self) -> Result<(), String>;
    fn daemon_running(&self) -> Result<bool, String>;
    fn start_proof(&self) -> Result<(), String>;
    fn handoff(&self, force: bool, wait: bool) -> Result<(), String>;
    async fn protected_runs(&self, force: bool, wait: bool) -> Result<Vec<String>, String>;
    fn stop(&self) -> Result<(), String>;
    fn original_daemon_gone(&self) -> Result<bool, String>;
    fn one_shot(&self, command: &mut Command) -> OperatorOutput;
    fn start(&self) -> Result<(), String>;
    fn confirm_restore(&self) -> Result<bool, String>;
}

fn execute(args: &[String], context: &OperatorContext, _host: &impl Host) -> OperatorOutput {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(super::run(args, context))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Admission,
    StartProof,
    Handoff,
    Stop,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Admission,
    DaemonRunning,
    StartProof,
    Handoff(bool, bool),
    ProtectedRuns(bool, bool),
    BackupPreflight,
    Stop,
    OriginalDaemonGone,
    OneShot,
    Start,
    Confirm,
}

#[derive(Default)]
struct SeenChild {
    args: Vec<OsString>,
    url: Option<OsString>,
}

#[derive(Default)]
struct FakeHost {
    trace: RefCell<Vec<Step>>,
    failure: Option<(Gate, String)>,
    configured_url: Option<&'static str>,
    cold: bool,
    preflight_error: Option<String>,
    preflight_args: RefCell<Vec<OsString>>,
    rehearsal: bool,
    protected_response: Option<(&'static str, &'static str)>,
    daemon_proof_error: Option<&'static str>,
    child: RefCell<SeenChild>,
    child_exit: i32,
    child_error: String,
    child_stdout: String,
    start_error: Option<&'static str>,
    confirm: Option<bool>,
    gone_after_failed_stop: bool,
    gone_unprovable: bool,
}

impl FakeHost {
    fn check(&self, step: Step, gate: Gate) -> Result<(), String> {
        self.trace.borrow_mut().push(step);
        match &self.failure {
            Some((failed, reason)) if *failed == gate => Err(reason.clone()),
            _ => Ok(()),
        }
    }
}

impl Host for FakeHost {
    fn variable(&self, name: &str) -> Option<OsString> {
        (name == DATABASE_ENV)
            .then_some(self.configured_url)
            .flatten()
            .map(OsString::from)
    }

    fn admission(&self) -> Result<(), String> {
        self.check(Step::Admission, Gate::Admission)
    }

    fn daemon_running(&self) -> Result<bool, String> {
        self.trace.borrow_mut().push(Step::DaemonRunning);
        Ok(!self.cold)
    }

    fn start_proof(&self) -> Result<(), String> {
        self.check(Step::StartProof, Gate::StartProof)
    }

    fn handoff(&self, force: bool, wait: bool) -> Result<(), String> {
        self.check(Step::Handoff(force, wait), Gate::Handoff)
    }

    async fn protected_runs(&self, force: bool, wait: bool) -> Result<Vec<String>, String> {
        self.trace
            .borrow_mut()
            .push(Step::ProtectedRuns(force, wait));
        let Some(response) = self.protected_response else {
            return Ok(Vec::new());
        };
        let (client, server) = serve(Some(response)).await;
        let mut messages = Vec::new();
        let cleared = clear_proved_runs(
            &client,
            async || {
                self.daemon_proof_error
                    .map_or(Ok(()), |error| Err(error.into()))
            },
            force,
            wait,
            |message, _| messages.push(message.to_owned()),
        )
        .await;
        if self.daemon_proof_error.is_none() {
            server.await.expect("protected-run fixture answered");
        } else {
            assert!(!server.is_finished(), "unproven daemon must get no probe");
            server.abort();
        }
        if cleared {
            Ok(messages)
        } else {
            Err(messages.join("\n"))
        }
    }

    fn stop(&self) -> Result<(), String> {
        self.check(Step::Stop, Gate::Stop)
    }

    fn original_daemon_gone(&self) -> Result<bool, String> {
        self.trace.borrow_mut().push(Step::OriginalDaemonGone);
        if self.gone_unprovable {
            return Err("daemon state unknown".into());
        }
        Ok(self.gone_after_failed_stop)
    }

    fn one_shot(&self, command: &mut Command) -> OperatorOutput {
        let args: Vec<_> = command.get_args().map(OsString::from).collect();
        if args.get(1).is_some_and(|arg| arg == "preflight") {
            self.trace.borrow_mut().push(Step::BackupPreflight);
            *self.preflight_args.borrow_mut() = args;
            return match &self.preflight_error {
                Some(stderr) => OperatorOutput {
                    exit: 1,
                    stdout: String::new(),
                    stderr: stderr.clone(),
                },
                None => OperatorOutput {
                    stdout: if self.rehearsal {
                        "{\"mode\":\"rehearsal\"}\n".into()
                    } else {
                        "{\"mode\":\"managed\"}\n".into()
                    },
                    ..OperatorOutput::default()
                },
            };
        }
        self.trace.borrow_mut().push(Step::OneShot);
        let url = command
            .get_envs()
            .find_map(|(key, value)| (key == DATABASE_ENV).then_some(value).flatten())
            .map(OsString::from);
        *self.child.borrow_mut() = SeenChild { args, url };
        OperatorOutput {
            exit: self.child_exit,
            stderr: self.child_error.clone(),
            stdout: self.child_stdout.clone(),
        }
    }

    fn start(&self) -> Result<(), String> {
        self.trace.borrow_mut().push(Step::Start);
        self.start_error.map_or(Ok(()), |error| Err(error.into()))
    }

    fn confirm_restore(&self) -> Result<bool, String> {
        self.trace.borrow_mut().push(Step::Confirm);
        self.confirm
            .ok_or_else(|| "no restore confirmation was read".into())
    }
}

fn context() -> (tempfile::TempDir, OperatorContext) {
    let root = tempfile::tempdir().expect("private fixture root");
    let cwd = root.path().to_path_buf();
    let context = OperatorContext {
        gobby_home: cwd.join("home"),
        bin_dir: cwd.join("bin"),
        cwd,
        search_path: None,
        session: None,
        daemon_url: None,
        cargo_target_dir: None,
    };
    (root, context)
}

fn invoke(args: &[&str], context: &OperatorContext, host: &FakeHost) -> OperatorOutput {
    let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
    execute(&args, context, host)
}

#[test]
fn goldens_replay() {
    for name in [
        "cli_v1a_hub_backup_help",
        "cli_v1a_hub_backup_unknown_subcommand",
    ] {
        let (_root, context) = context();
        let golden = CliGolden::load(name).expect(name);
        let host = FakeHost::default();
        let output = execute(&golden.invocation.argv[1..], &context, &host);
        golden.assert_output(output.exit, &output.stdout, &output.stderr);
        assert!(host.trace.borrow().is_empty(), "{name}");
    }

    let (_root, context) = context();
    let golden = CliGolden::load("cli_v1a_hub_backup_refused").expect("refused golden");
    let host = FakeHost {
        preflight_error: Some(golden.response.stderr.clone()),
        ..FakeHost::default()
    };
    let output = execute(&golden.invocation.argv[1..], &context, &host);
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert_eq!(host.trace.borrow().last(), Some(&Step::BackupPreflight));
    assert!(!host.trace.borrow().contains(&Step::Stop));
}

#[test]
fn restore_goldens_replay() {
    let (root, context) = context();
    let missing = root.path().join("no-such-backup");
    for (name, argv) in [
        (
            "cli_v1a_hub_backup_restore_missing_backup",
            vec![
                "restore",
                missing.to_str().expect("UTF-8 fixture path"),
                "--database-url",
                URL,
                "--yes",
            ],
        ),
        (
            "cli_v1a_hub_backup_restore_missing_database_url",
            vec!["restore", "."],
        ),
    ] {
        let golden = CliGolden::load(name).expect(name);
        let host = FakeHost::default();
        let output = invoke(&argv, &context, &host);
        assert_eq!(output.exit, golden.response.exit, "{name}");
        assert_eq!(output.stdout, golden.response.stdout, "{name}");
        assert_eq!(
            output.stderr,
            golden
                .response
                .stderr
                .replace("@root:cwd@", &context.cwd.display().to_string()),
            "{name}"
        );
        assert!(!host.trace.borrow().contains(&Step::OneShot), "{name}");
    }
}

#[test]
fn refusals_come_before_the_stop() {
    let (_root, context) = context();
    let host = FakeHost::default();
    let output = invoke(&["--force", "--wait"], &context, &host);
    assert_eq!(output.exit, 2);
    assert!(output
        .stderr
        .contains("--force and --wait are mutually exclusive"));
    assert!(host.trace.borrow().is_empty());

    for (failure, mut expected) in [
        ((Gate::Admission, "activation refused"), vec![]),
        (
            (Gate::StartProof, "start proof refused"),
            vec![Step::Admission, Step::BackupPreflight, Step::DaemonRunning],
        ),
        (
            (Gate::Handoff, "pending handoff"),
            vec![
                Step::Admission,
                Step::BackupPreflight,
                Step::DaemonRunning,
                Step::StartProof,
            ],
        ),
    ] {
        expected.push(match failure.0 {
            Gate::Admission => Step::Admission,
            Gate::StartProof => Step::StartProof,
            Gate::Handoff => Step::Handoff(true, false),
            Gate::Stop => unreachable!("not an admission gate"),
        });
        let host = FakeHost {
            failure: Some((failure.0, failure.1.to_owned())),
            ..FakeHost::default()
        };
        let output = invoke(&["--force"], &context, &host);
        assert_ne!(output.exit, 0, "{}", failure.1);
        assert!(output.stderr.contains(failure.1));
        assert_eq!(*host.trace.borrow(), expected);
    }

    let held = FakeHost {
        preflight_error: Some(format!("Error: {HELD}\n")),
        ..FakeHost::default()
    };
    let output = invoke(&[], &context, &held);
    assert_ne!(output.exit, 0);
    assert!(output.stderr.contains(HELD));
    assert_eq!(
        *held.trace.borrow(),
        [Step::Admission, Step::BackupPreflight]
    );

    for args in [&[][..], &["--wait"][..]] {
        let host = FakeHost {
            protected_response: Some(("200 OK", "{}")),
            ..FakeHost::default()
        };
        let output = invoke(args, &context, &host);
        assert_ne!(output.exit, 0);
        assert!(output.stderr.contains("held no valid run list"));
        assert!(!host.trace.borrow().contains(&Step::Stop));
    }

    let forced_unknown = FakeHost {
        protected_response: Some(("200 OK", "{}")),
        ..FakeHost::default()
    };
    let output = invoke(&["--force"], &context, &forced_unknown);
    assert_eq!(output.exit, 0);
    assert!(output
        .stderr
        .contains("proceeding without knowing whether a cron run is active"));
    assert!(forced_unknown
        .trace
        .borrow()
        .ends_with(&[Step::Stop, Step::OneShot, Step::Start]));

    let proven_active = FakeHost {
        protected_response: Some(("200 OK", r#"{"runs":[{"job_name":"fixture"}]}"#)),
        ..FakeHost::default()
    };
    let output = invoke(&["--force"], &context, &proven_active);
    assert_eq!(output.exit, 0);
    assert!(output
        .stderr
        .contains("Interrupting protected cron run fixture"));
    assert!(proven_active
        .trace
        .borrow()
        .ends_with(&[Step::Stop, Step::OneShot, Step::Start]));

    let unproven_daemon = FakeHost {
        protected_response: Some(("200 OK", "{\"runs\":[]}")),
        daemon_proof_error: Some("daemon identity changed before the probe"),
        ..FakeHost::default()
    };
    let output = invoke(&["--force"], &context, &unproven_daemon);
    assert_ne!(output.exit, 0);
    assert!(output.stderr.contains("daemon identity changed"));
    assert!(!unproven_daemon.trace.borrow().contains(&Step::Stop));
}

#[test]
fn the_daemon_returns_after_a_failure() {
    let (_root, context) = context();
    let host = FakeHost {
        child_exit: 1,
        child_error: "Error: capture failed\n".into(),
        ..FakeHost::default()
    };
    let output = invoke(&["--wait"], &context, &host);
    assert_ne!(output.exit, 0);
    assert!(output.stderr.contains("capture failed"));
    assert_eq!(
        *host.trace.borrow(),
        [
            Step::Admission,
            Step::BackupPreflight,
            Step::DaemonRunning,
            Step::StartProof,
            Step::Handoff(false, true),
            Step::ProtectedRuns(false, true),
            Step::Stop,
            Step::OneShot,
            Step::Start
        ]
    );

    for (gone_after_failed_stop, gone_unprovable) in [(false, false), (false, true), (true, false)]
    {
        let refused_stop = FakeHost {
            failure: Some((Gate::Stop, "stop failed".into())),
            gone_after_failed_stop,
            gone_unprovable,
            ..FakeHost::default()
        };
        let output = invoke(&[], &context, &refused_stop);
        assert_ne!(output.exit, 0);
        assert!(output.stderr.contains("stop failed"));
        let trace = refused_stop.trace.borrow();
        assert!(!trace.contains(&Step::OneShot));
        assert!(trace.contains(&Step::OriginalDaemonGone));
        assert_eq!(trace.contains(&Step::Start), gone_after_failed_stop);
        if !gone_after_failed_stop {
            assert!(output.stderr.contains("gobby start"));
            assert!(output.stderr.contains(if gone_unprovable {
                "daemon state unknown"
            } else {
                "still running"
            }));
        }
    }

    let cold = FakeHost {
        cold: true,
        child_exit: 1,
        ..FakeHost::default()
    };
    let output = invoke(&[], &context, &cold);
    assert_ne!(output.exit, 0);
    assert_eq!(
        *cold.trace.borrow(),
        [
            Step::Admission,
            Step::BackupPreflight,
            Step::DaemonRunning,
            Step::OneShot
        ]
    );
    let preflight_args = cold.preflight_args.borrow();
    let run_args = cold.child.borrow();
    let default_output = output_arg(&preflight_args);
    assert_eq!(output_arg(&run_args.args), default_output);
    assert!(
        std::path::Path::new(default_output).starts_with(context.gobby_home.join("backups/hub"))
    );

    let rehearsal = FakeHost {
        rehearsal: true,
        ..FakeHost::default()
    };
    let output = invoke(&[], &context, &rehearsal);
    assert_eq!(output.exit, 0);
    assert_eq!(
        *rehearsal.trace.borrow(),
        [Step::Admission, Step::BackupPreflight, Step::OneShot]
    );

    let interrupted = FakeHost {
        child_exit: 130,
        ..FakeHost::default()
    };
    let output = invoke(&[], &context, &interrupted);
    assert_ne!(output.exit, 0);
    assert!(interrupted
        .trace
        .borrow()
        .ends_with(&[Step::Stop, Step::OneShot, Step::Start]));

    let backup = context.cwd.join("verified-backup");
    let backup_arg = backup.to_str().expect("UTF-8 fixture backup path");
    let report =
        serde_json::json!({"manifest_path": backup.join("manifest.json")}).to_string() + "\n";
    for start_error in [None, Some("start failed")] {
        let successful_capture = FakeHost {
            child_stdout: report.clone(),
            start_error,
            ..FakeHost::default()
        };
        let output = invoke(
            &["--output", backup_arg, "--json"],
            &context,
            &successful_capture,
        );
        assert_eq!(output.stdout, report);
        assert_eq!(output.exit == 0, start_error.is_none());
        if let Some(error) = start_error {
            assert!(output.stderr.contains(error));
            assert!(output.stderr.contains(backup_arg));
            assert!(output.stderr.contains("backup succeeded"));
            assert!(output.stderr.contains("daemon is down"));
        }
        assert_eq!(
            successful_capture.child.borrow().args,
            [
                OsString::from("hub-backup"),
                OsString::from("run"),
                OsString::from("--output"),
                backup.as_os_str().to_owned(),
                OsString::from("--json")
            ]
        );
        assert_eq!(
            output_arg(&successful_capture.preflight_args.borrow()),
            backup.as_os_str()
        );
        assert!(successful_capture.trace.borrow().ends_with(&[
            Step::Stop,
            Step::OneShot,
            Step::Start
        ]));
    }
}

fn output_arg(args: &[OsString]) -> &std::ffi::OsStr {
    args.windows(2)
        .find(|pair| pair[0] == "--output")
        .expect("one-shot has an explicit output")[1]
        .as_os_str()
}

#[test]
fn the_url_stays_in_the_environment() {
    let (_root, context) = context();
    for (args, configured_url) in [
        (
            vec!["restore", ".", "--database-url", URL, "--clean", "--yes"],
            None,
        ),
        (vec!["restore", ".", "--clean", "--yes"], Some(URL)),
    ] {
        let host = FakeHost {
            configured_url,
            cold: true,
            ..FakeHost::default()
        };
        let output = invoke(&args, &context, &host);
        assert_eq!(output.exit, 0);
        assert!(!output.stdout.contains("synthetic-secret"));
        assert!(!output.stderr.contains("synthetic-secret"));
        let child = host.child.borrow();
        assert_eq!(child.url.as_deref(), Some(std::ffi::OsStr::new(URL)));
        assert_eq!(
            child.args,
            [
                OsString::from("hub-backup"),
                OsString::from("restore"),
                context.cwd.as_os_str().to_owned(),
                OsString::from("--clean")
            ]
        );
        assert!(!host.trace.borrow().contains(&Step::Stop));
    }
}

#[test]
fn a_partial_restore_is_a_failure() {
    let (_root, context) = context();
    let running = FakeHost {
        configured_url: Some(URL),
        ..FakeHost::default()
    };
    let output = invoke(&["restore", ".", "--yes"], &context, &running);
    assert_ne!(output.exit, 0);
    assert!(output.stderr.contains("Stop the daemon first: gobby stop"));
    assert!(!running.trace.borrow().contains(&Step::OneShot));

    for confirm in [Some(false), None] {
        let unconfirmed = FakeHost {
            configured_url: Some(URL),
            cold: true,
            confirm,
            ..FakeHost::default()
        };
        let output = invoke(&["restore", "."], &context, &unconfirmed);
        match confirm {
            Some(false) => {
                assert_eq!(output.exit, 0);
                assert_eq!(output.stdout, "Aborted.\n");
            }
            _ => assert_eq!(output.exit, 1),
        }
        assert_eq!(unconfirmed.trace.borrow().last(), Some(&Step::Confirm));
        assert!(!unconfirmed.trace.borrow().contains(&Step::OneShot));
    }

    let host = FakeHost {
        child_exit: 1,
        child_error: format!("Error: files_home restore failed after writing some files: {URL}\n"),
        configured_url: Some(URL),
        cold: true,
        ..FakeHost::default()
    };
    let output = invoke(&["restore", ".", "--yes"], &context, &host);
    assert_ne!(output.exit, 0);
    assert!(output.stdout.is_empty());
    assert!(output.stderr.contains("files_home restore failed"));
    assert!(!output.stderr.contains("synthetic-secret"));
    let trace = host.trace.borrow();
    assert_eq!(trace.last(), Some(&Step::OneShot));
    assert!(!trace.contains(&Step::Stop));
    assert!(!trace.contains(&Step::Start));
}
