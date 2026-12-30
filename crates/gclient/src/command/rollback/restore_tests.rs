use serde::Deserialize;

use super::{bin, now};

#[derive(Deserialize)]
struct Golden {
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

#[test]
fn goldens_replay() {
    let bin = bin();
    for text in [
        include_str!(
            "../../../../../tests/contracts/v3/cli_v1a_rollback_restore_absent_generation.json"
        ),
        include_str!("../../../../../tests/contracts/v3/cli_v1a_rollback_restore_bin_and_all.json"),
    ] {
        let golden: Golden = serde_json::from_str(text).expect("parse a rollback restore golden");
        let argv = &golden.invocation.argv;
        let output = lifecycle::replay(&argv[2..], bin.path());
        assert_eq!(output.stderr, golden.response.stderr, "{argv:?}");
        assert_eq!(output.exit, golden.response.exit, "{argv:?}");
        assert_eq!(output.stdout, golden.response.stdout, "{argv:?}");
    }
}

#[cfg(unix)]
mod lifecycle {
    use std::cell::RefCell;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::{ffi::OsString, fs, io};

    use gobby_core::installed_set::promotion::generations::retain_outgoing;
    use gobby_core::installed_set::promotion::restore::RestoreSource;
    use serde_json::Value;
    use tempfile::TempDir;

    use super::super::{bin, hold, now, seed, state};
    use crate::command::cutover::Host as LifecycleHost;
    use crate::command::operator::OperatorOutput;
    use crate::command::rollback::restore;

    pub(super) fn replay(arguments: &[String], bin_dir: &Path) -> OperatorOutput {
        restore::execute_fixture(
            arguments,
            bin_dir,
            now(),
            RestoreSource {
                checkout: bin_dir,
                git: Path::new(GIT),
            },
            &Host::default(),
            |_| panic!("a usage or generation lookup error cannot reach candidate proof"),
            |_| panic!("a usage or generation lookup error cannot reach restart verification"),
        )
    }

    const RETAINED: &str = "9.1.2";
    const OUTGOING: &str = "9.2.0";
    const GIT: &str = "/usr/bin/git";
    const IDENTITY: &str =
        include_str!("../../../../../src/gobby/storage/schema_expected_identity.json");

    struct Fixture {
        bin: TempDir,
        source: TempDir,
        generation: String,
    }

    impl Fixture {
        fn new() -> Self {
            let bin = bin();
            let source = tempfile::tempdir().unwrap();
            git(source.path(), &["init", "--quiet"]);
            git(
                source.path(),
                &["commit", "--quiet", "--allow-empty", "-m", "fixture"],
            );
            git(source.path(), &["tag", "port/CP-RUNNER-CUT"]);
            let commit = git(source.path(), &["rev-parse", "HEAD"]);
            fs::write(bin.path().join(".gdaemon-schema-identity.json"), IDENTITY).unwrap();
            executable(bin.path(), RETAINED);
            let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let retained = Command::new("uv")
                .current_dir(workspace)
                .env("GOBBY_HOME", bin.path())
                .args(["run", "--no-sync", "--offline", "python", "-I", "-c"])
                .arg(concat!(
                    "from pathlib import Path\n",
                    "from sys import argv\n",
                    "from gobby.install.bin_generations import record_promotion, retain_outgoing\n",
                    "bin_dir = Path(argv[1])\n",
                    "record_promotion(bin_dir, ['gdaemon'], source_commit=argv[2])\n",
                    "generation = retain_outgoing(bin_dir, ['gdaemon'])\n",
                    "assert generation is not None\n",
                    "print(generation.id)\n",
                ))
                .arg(bin.path())
                .arg(commit.trim())
                .output()
                .expect("write the Python generation fixture");
            assert!(retained.status.success(), "{retained:?}");
            let generation = String::from_utf8(retained.stdout)
                .unwrap()
                .trim()
                .to_owned();
            assert!(!generation.is_empty(), "Python must retain a generation");
            executable(bin.path(), OUTGOING);
            Self {
                bin,
                source,
                generation,
            }
        }

        fn installed(&self) -> PathBuf {
            self.bin.path().join("gdaemon")
        }

        fn restore(&self, host: &Host<'_>) -> OperatorOutput {
            restore::execute_fixture(
                std::slice::from_ref(&self.generation),
                self.bin.path(),
                now(),
                RestoreSource {
                    checkout: self.source.path(),
                    git: Path::new(GIT),
                },
                host,
                |candidate| {
                    let candidate = candidate.expect("restore must offer a staged gdaemon");
                    assert!(fs::read_to_string(candidate).unwrap().contains(RETAINED));
                    host.calls.borrow_mut().push("proof");
                    host.refuse_proof
                        .then(|| "candidate start proof refused".into())
                },
                |bin_dir| {
                    assert_eq!(bin_dir, self.bin.path().canonicalize().unwrap());
                    host.calls.borrow_mut().push("verify");
                    if host.refuse_verification {
                        return Err(io::Error::other("restart target check failed"));
                    }
                    Ok(())
                },
            )
        }
    }

    fn git(checkout: &Path, arguments: &[&str]) -> String {
        let output = Command::new(GIT)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(checkout)
            .args([
                "-c",
                "user.name=Restore Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(arguments)
            .output()
            .expect("run Git in the temporary restore checkout");
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn executable(bin_dir: &Path, version: &str) {
        let script = format!("#!/bin/sh\nprintf '%s\\n' 'gdaemon {version}'\n");
        seed(bin_dir, "gdaemon", script.as_bytes(), Some(version));
        fs::set_permissions(bin_dir.join("gdaemon"), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[derive(Default)]
    struct Host<'a> {
        calls: RefCell<Vec<&'static str>>,
        refuse_admission: bool,
        refuse_proof: bool,
        refuse_protected_runs: bool,
        refuse_stop: bool,
        refuse_verification: bool,
        on_stop: Option<&'a dyn Fn()>,
    }

    impl LifecycleHost for Host<'_> {
        fn variable(&self, _: &str) -> Option<OsString> {
            None
        }

        fn admission(&self) -> Option<&'static str> {
            self.refuse_admission
                .then_some("operator admission refused")
        }

        fn protected_runs(&self, _: bool) -> Result<(), String> {
            self.calls.borrow_mut().push("protected runs");
            if self.refuse_protected_runs {
                return Err("restart-protected runs are active".into());
            }
            Ok(())
        }

        fn stop(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("stop");
            if self.refuse_stop {
                return Err("stop refused".into());
            }
            if let Some(on_stop) = self.on_stop {
                on_stop();
            }
            Ok(())
        }

        fn start(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("start");
            Ok(())
        }
    }

    #[test]
    fn a_python_generation_is_restored() {
        let fixture = Fixture::new();
        let host = Host::default();
        let output = fixture.restore(&host);
        assert_eq!(output.exit, 0, "{output:?}");
        assert!(output.stdout.contains(&fixture.generation), "{output:?}");
        assert!(
            output
                .stdout
                .contains(&format!("Burned the outgoing gdaemon {OUTGOING}")),
            "{output:?}"
        );
        assert!(state(fixture.bin.path())["burned"]["gdaemon"]
            .get(OUTGOING)
            .is_some());
        let binary = fs::read_to_string(fixture.installed()).unwrap();
        assert!(binary.contains(RETAINED), "{binary}");
        assert_eq!(
            *host.calls.borrow(),
            ["proof", "protected runs", "stop", "verify", "start"]
        );
    }

    #[test]
    fn a_failed_restore_reports_its_warnings() {
        let fixture = Fixture::new();
        let bin_dir = fixture.bin.path();
        retain_outgoing(bin_dir, &["gdaemon"], now())
            .unwrap()
            .unwrap();
        let corrupt_promotion_index = || {
            // Retention already captured these bytes. Only the subsequent promotion record fails.
            let mut state = state(bin_dir);
            state["installed"] = Value::Bool(false);
            fs::write(bin_dir.join("generations/state.json"), state.to_string()).unwrap();
        };
        let host = Host {
            refuse_verification: true,
            on_stop: Some(&corrupt_promotion_index),
            ..Host::default()
        };
        let output = fixture.restore(&host);
        assert_eq!(output.exit, 1, "{output:?}");
        assert_eq!(
            output
                .stderr
                .matches("could not record binary promotion")
                .count(),
            1,
            "{output:?}"
        );
        assert!(
            output.stderr.contains("restart target check failed"),
            "{output:?}"
        );
        assert!(
            output
                .stderr
                .contains("the daemon is stopped and was not restarted"),
            "{output:?}"
        );
        assert!(state(bin_dir)["burned"]["gdaemon"].get(OUTGOING).is_some());
        assert_eq!(
            *host.calls.borrow(),
            ["proof", "protected runs", "stop", "verify"]
        );
    }

    #[test]
    fn stored_text_is_escaped() {
        let fixture = Fixture::new();
        let bin_dir = fixture.bin.path();
        let malicious_task = "task\r\nextra line";
        let token = hold(bin_dir, malicious_task);
        let mut state = state(bin_dir);
        let expiry = "2099-06-15T12:00:00+00:00";
        state["hold"]["expires_at"] = Value::String(format!("{expiry}\n"));
        fs::write(bin_dir.join("generations/state.json"), state.to_string()).unwrap();
        let host = Host::default();
        let output = fixture.restore(&host);
        assert_eq!(output.exit, 1, "{output:?}");
        assert!(output.stderr.contains("task\\r\\nextra line"), "{output:?}");
        assert!(
            output.stderr.contains(&format!("{expiry}\\n")),
            "{output:?}"
        );
        assert!(!output.stderr.contains(malicious_task), "{output:?}");
        assert!(!output.stderr.contains(&token), "{output:?}");
        assert!(host.calls.borrow().is_empty());
    }

    #[test]
    fn a_refusal_stops_nothing() {
        let fixture = Fixture::new();
        let before = fs::read(fixture.installed()).unwrap();
        let metadata = fs::metadata(fixture.installed()).unwrap();
        let state_before = state(fixture.bin.path());
        let rows: [(Host<'_>, &str, &[&str]); 4] = [
            (
                Host {
                    refuse_admission: true,
                    ..Host::default()
                },
                "operator admission refused",
                &[],
            ),
            (
                Host {
                    refuse_proof: true,
                    ..Host::default()
                },
                "candidate start proof refused",
                &["proof"],
            ),
            (
                Host {
                    refuse_protected_runs: true,
                    ..Host::default()
                },
                "restart-protected runs are active",
                &["proof", "protected runs"],
            ),
            (
                Host {
                    refuse_stop: true,
                    ..Host::default()
                },
                "the daemon did not stop, so nothing was replaced",
                &["proof", "protected runs", "stop"],
            ),
        ];
        let outputs = rows.map(|(host, expected, calls)| {
            let output = fixture.restore(&host);
            assert_eq!(fs::read(fixture.installed()).unwrap(), before);
            assert_eq!(
                fs::metadata(fixture.installed()).unwrap().ino(),
                metadata.ino()
            );
            assert_eq!(state(fixture.bin.path()), state_before);
            (output, host.calls.into_inner(), expected, calls)
        });
        for (output, calls, expected, expected_calls) in outputs {
            assert_eq!(output.exit, 1, "{output:?}");
            assert!(output.stderr.contains(expected), "{expected}: {output:?}");
            assert_eq!(calls, expected_calls);
        }
    }
}
