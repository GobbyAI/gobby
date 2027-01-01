use std::path::Path;

use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator_dispatch::{self, OperatorContext};

#[path = "../../../tests/support/pack_goldens.rs"]
mod pack_goldens;

#[tokio::test]
async fn goldens_replay() -> anyhow::Result<()> {
    pack_goldens::assert_all_cases_assigned(Path::new(env!("CARGO_MANIFEST_DIR")))?;
    let root = tempfile::tempdir().expect("isolated command directory");
    let context = OperatorContext {
        config_path: None,
        cwd: root.path().to_path_buf(),
        gobby_home: root.path().join("home"),
        bin_dir: root.path().join("bin"),
        search_path: Some(root.path().join("empty-path").into_os_string()),
        session: None,
        daemon_url: Some("http://127.0.0.1:0".into()),
        cargo_target_dir: None,
    };

    for name in pack_goldens::CLIENT_REFUSALS {
        let golden = CliGolden::load(name).expect(name);
        let cwd = context.cwd.to_str().expect("UTF-8 fixture directory");
        let arguments = golden
            .invocation
            .argv
            .iter()
            .map(|argument| argument.replace("@root:cwd@", cwd))
            .collect::<Vec<_>>();
        let output = operator_dispatch::run(&arguments, &context).await;
        golden.assert_output(
            output.exit,
            &output.stdout,
            &output.stderr.replace(cwd, "@root:cwd@"),
        );
        assert!(!context.gobby_home.exists(), "{name} touched Gobby home");
    }
    Ok(())
}

#[cfg(unix)]
#[path = "tests/client_fixture.rs"]
mod client_fixture;

#[cfg(unix)]
mod lifecycle {
    use std::fs;
    use std::net::Ipv4Addr;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::process::{Command, ExitStatus};
    use std::time::Duration;

    use anyhow::{Context as _, Result};
    use gobby_core::activation;
    use gobby_core::pid_file::{claim_pid_file, Role};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    use super::OperatorContext;
    use crate::command::operator::OperatorOutput;
    use crate::command::pack::{
        pack_with_admission, transact, unpack_with_admission, unpack_with_lifecycle, Verb,
    };

    const REQUEST_LIMIT: Duration = Duration::from_secs(4);
    const PROTECTED: &str = "/api/admin/cron/protected-runs";
    const SHUTDOWN: &str = "/api/admin/shutdown/checked";

    fn archive(root: &Path) -> Result<String> {
        let src = root.join("archive-source");
        fs::create_dir_all(src.join("gobby/session_summaries"))?;
        fs::write(
            src.join("gobby/session_summaries/fixture.md"),
            b"restore fixture\n",
        )?;
        let archive = root.join("unpack-fixture.tar.gz");
        let output = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .args(["-C"])
            .arg(src)
            .arg("gobby/session_summaries/fixture.md")
            .output()?;
        anyhow::ensure!(output.status.success(), "fixture archive creation failed");
        Ok(archive
            .to_str()
            .context("fixture archive path is not UTF-8")?
            .into())
    }

    async fn answer(
        listener: &TcpListener,
        request_line: &str,
        status: &str,
        body: &str,
    ) -> Result<()> {
        let (socket, _) = tokio::time::timeout(REQUEST_LIMIT, listener.accept()).await??;
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        tokio::time::timeout(REQUEST_LIMIT, async {
            socket.read_line(&mut line).await?;
            anyhow::ensure!(line.trim_end() == request_line, "unexpected fixture request: {line:?}");
            loop {
                line.clear();
                anyhow::ensure!(socket.read_line(&mut line).await? > 0, "incomplete fixture request");
                if line == "\r\n" {
                    break;
                }
            }
            let mut stream = socket.into_inner();
            stream
                .write_all(format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                ).as_bytes())
                .await?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Refusal {
        Seat,
        StartProof,
        ProtectedRun,
        UnreadableProtectedRuns,
        Handoff,
    }

    fn start_proof_fixture(bin: &Path, refusal: Refusal) -> Result<()> {
        fs::create_dir(bin)?;
        if refusal == Refusal::StartProof {
            fs::write(bin.join("refuse-start-proof"), b"")?;
        }
        let gdaemon = bin.join("gdaemon");
        fs::write(
            &gdaemon,
            r#"#!/bin/sh
bin=${0%/*}
printf '%s\n' "$1" >> "$bin/commands"
case "$1" in
    start-proof)
        if [ -f "$bin/refuse-start-proof" ]; then
            printf 'fixture cannot start the daemon\n' >&2
            exit 1
        fi
        exit 0 ;;
    handoff-guard) exit 0 ;;
    unpack)
        case " $* " in
            *' --dry-run '*) exit 0 ;;
        esac ;;
esac
printf '%s\n' "$1" >> "$bin/unexpected"
printf 'unexpected fixture child operation\n' >&2
exit 99
"#,
        )?;
        fs::set_permissions(gdaemon, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[tokio::test]
    async fn refusals_come_before_the_stop() -> Result<()> {
        for (refusal, expected) in [
            (Refusal::Seat, "spawned_agent_refused"),
            (Refusal::StartProof, "fixture cannot start the daemon"),
            (Refusal::ProtectedRun, "fixture protected run"),
            (Refusal::UnreadableProtectedRuns, "held no valid run list"),
            (Refusal::Handoff, "a handoff is pending"),
        ] {
            let root = tempfile::tempdir()?;
            let home = root.path().join("home");
            fs::create_dir(&home)?;
            let pid_file = home.join("gobby.pid");
            let _claim = claim_pid_file(&pid_file, Role::Daemon)?.context("fixture daemon lock")?;
            let before = fs::read(&pid_file)?;
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let bootstrap = home.join("bootstrap.yaml");
            fs::write(&bootstrap, b"datastore_mode: local\n")?;
            fs::set_permissions(bootstrap, fs::Permissions::from_mode(0o600))?;
            let bin = root.path().join("bin");
            start_proof_fixture(&bin, refusal)?;
            let context = OperatorContext {
                config_path: None,
                cwd: root.path().to_path_buf(),
                gobby_home: home.clone(),
                bin_dir: bin.clone(),
                search_path: Some(root.path().join("empty-path").into_os_string()),
                session: None,
                daemon_url: Some(format!("http://{}", listener.local_addr()?)),
                cargo_target_dir: None,
            };
            let mut arguments = vec![archive(root.path())?, "--no-postgres".to_owned()];
            if refusal == Refusal::UnreadableProtectedRuns {
                arguments.push("--force".to_owned());
            }
            let server = async {
                if matches!(
                    refusal,
                    Refusal::ProtectedRun | Refusal::UnreadableProtectedRuns | Refusal::Handoff
                ) {
                    let runs = match refusal {
                        Refusal::ProtectedRun => {
                            r#"{"runs":[{"job_name":"fixture protected run","elapsed_seconds":2.0,"remaining_seconds":4.0}]}"#
                        }
                        Refusal::UnreadableProtectedRuns => r#"{"runs":"unavailable"}"#,
                        _ => r#"{"runs":[]}"#,
                    };
                    answer(
                        &listener,
                        &format!("GET {PROTECTED} HTTP/1.1"),
                        "200 OK",
                        runs,
                    )
                    .await?;
                    if refusal == Refusal::Handoff {
                        answer(
                            &listener,
                            &format!("POST {SHUTDOWN}?force=false&terminals=false HTTP/1.1"),
                            "409 Conflict",
                            r#"{"status":"handoff_pending"}"#,
                        )
                        .await?;
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            let (output, served) = tokio::join!(
                unpack_with_admission(&arguments, &context, || {
                    if refusal == Refusal::Seat {
                        activation::refusal("unpack", true)
                    } else {
                        None
                    }
                }),
                server,
            );
            assert_eq!(output.exit, 1, "{expected}: {output:?}");
            assert!(output.stderr.contains(expected), "{expected}: {output:?}");
            if matches!(
                refusal,
                Refusal::ProtectedRun | Refusal::UnreadableProtectedRuns
            ) {
                assert!(output.stderr.contains("gobby stop --force"), "{output:?}");
            }
            served?;
            let commands = bin.join("commands");
            assert!(
                !bin.join("unexpected").exists(),
                "refusal ran an unexpected child operation"
            );
            if refusal == Refusal::Seat {
                assert!(!commands.exists(), "refused seat reached the child");
            } else {
                let commands = fs::read_to_string(commands)?;
                assert!(commands.lines().any(|command| command == "start-proof"));
                if refusal == Refusal::StartProof {
                    assert!(!commands.lines().any(|command| command == "handoff-guard"));
                }
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(80), listener.accept())
                    .await
                    .is_err()
            );
            assert_eq!(fs::read(pid_file)?, before, "the daemon was stopped");
            assert!(
                !home.join("session_summaries").exists(),
                "archive was applied"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_daemon_returns_after_a_failure() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let bin = root.path().join("bin");
        fs::create_dir(&home)?;
        fs::create_dir(&bin)?;
        let bootstrap = home.join("bootstrap.yaml");
        fs::write(&bootstrap, b"datastore_mode: local\n")?;
        fs::set_permissions(bootstrap, fs::Permissions::from_mode(0o600))?;
        let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)?
            .context("fixture daemon lock")?;
        let trace = bin.join("trace");
        let gdaemon = bin.join("gdaemon");
        fs::write(
            &gdaemon,
            r#"#!/bin/sh
case "$1" in
    start-proof|handoff-guard) exit 0 ;;
esac
case " $* " in
    *' --dry-run '*) exit 0 ;;
esac
[ "$1" = unpack ] || exit 98
printf 'unpack began\n' >> "${0%/*}/trace"
printf 'fixture unpack failure\n' >&2
printf 'unpack ended\n' >> "${0%/*}/trace"
exit 1
"#,
        )?;
        fs::set_permissions(&gdaemon, fs::Permissions::from_mode(0o755))?;
        let context = OperatorContext {
            config_path: None,
            cwd: root.path().to_path_buf(),
            gobby_home: home,
            bin_dir: bin,
            search_path: Some(root.path().join("empty-path").into_os_string()),
            session: None,
            daemon_url: Some("http://127.0.0.1:0".into()),
            cargo_target_dir: None,
        };
        let arguments = [archive(root.path())?, "--no-postgres".to_owned()];
        let output = unpack_with_lifecycle(
            &arguments,
            &context,
            async || {
                drop(claim);
                fs::write(&trace, "daemon stopped\n").expect("record fixture stop");
                OperatorOutput::default()
            },
            async || {
                let before_start = fs::read_to_string(&trace).expect("recorded unpack");
                assert_eq!(before_start, "daemon stopped\nunpack began\nunpack ended\n");
                fs::write(&trace, format!("{before_start}daemon started\n"))
                    .expect("record restart");
                OperatorOutput::default()
            },
        )
        .await;
        assert_eq!(output.exit, 1);
        assert!(
            output.stderr.contains("fixture unpack failure"),
            "{output:?}"
        );
        assert_eq!(
            fs::read_to_string(trace)?,
            "daemon stopped\nunpack began\nunpack ended\ndaemon started\n"
        );
        Ok(())
    }

    fn recovery_fixture(root: &Path, child: &str) -> Result<OperatorContext> {
        let home = root.join("home");
        let bin = root.join("bin");
        fs::create_dir(&home)?;
        fs::create_dir(&bin)?;
        let bootstrap = home.join("bootstrap.yaml");
        fs::write(&bootstrap, b"datastore_mode: local\n")?;
        fs::set_permissions(bootstrap, fs::Permissions::from_mode(0o600))?;
        let gdaemon = bin.join("gdaemon");
        let wrapper = r#"#!/bin/sh
case "$1" in
    start-proof|handoff-guard) exit 0 ;;
esac
case " $* " in
    *' --dry-run '*) exit 0 ;;
esac
case "$1" in
    pack|unpack) ;;
    *) exit 98 ;;
esac
"#;
        fs::write(&gdaemon, format!("{wrapper}{child}"))?;
        fs::set_permissions(gdaemon, fs::Permissions::from_mode(0o755))?;
        Ok(OperatorContext {
            config_path: None,
            cwd: root.to_path_buf(),
            gobby_home: home,
            bin_dir: bin,
            search_path: Some(root.join("empty-path").into_os_string()),
            session: None,
            daemon_url: Some("http://127.0.0.1:0".into()),
            cargo_target_dir: None,
        })
    }

    #[tokio::test]
    async fn failed_stop_does_not_restart_a_live_original() -> Result<()> {
        let root = tempfile::tempdir()?;
        let context = recovery_fixture(root.path(), "exit 98\n")?;
        let claim = claim_pid_file(&context.gobby_home.join("gobby.pid"), Role::Daemon)?
            .context("fixture daemon lock")?;
        let started = context.cwd.join("started");
        let output = unpack_with_lifecycle(
            &[archive(root.path())?, "--no-postgres".to_owned()],
            &context,
            async || {
                // The live test process represents the daemon that released the singleton.
                drop(claim);
                OperatorOutput {
                    exit: 1,
                    ..OperatorOutput::default()
                }
            },
            async || {
                fs::write(&started, b"unexpected start").expect("record fixture start");
                OperatorOutput::default()
            },
        )
        .await;
        assert_eq!(output.exit, 1, "{output:?}");
        assert!(
            !started.exists(),
            "restarted beside the living original daemon"
        );
        assert!(output.stderr.contains("gobby start"), "{output:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_partial_restore_leaves_the_daemon_stopped() -> Result<()> {
        let output = unpack_without_restart(4).await?;
        assert_eq!(output.exit, 4, "{output:?}");
        Ok(())
    }

    #[tokio::test]
    async fn an_unpack_panic_leaves_the_daemon_stopped() -> Result<()> {
        let output = unpack_without_restart(101).await?;
        assert_eq!(output.exit, 101, "{output:?}");
        Ok(())
    }

    async fn unpack_without_restart(code: i32) -> Result<OperatorOutput> {
        let root = tempfile::tempdir()?;
        let context = recovery_fixture(
            root.path(),
            &format!("printf 'fixture partial restore failure\\n' >&2\nexit {code}\n"),
        )?;
        let claim = claim_pid_file(&context.gobby_home.join("gobby.pid"), Role::Daemon)?
            .context("fixture daemon lock")?;
        let started = context.cwd.join("started");
        let output = unpack_with_lifecycle(
            &[archive(root.path())?, "--no-postgres".to_owned()],
            &context,
            async || {
                drop(claim);
                OperatorOutput::default()
            },
            async || {
                fs::write(&started, b"unexpected start").expect("record fixture start");
                OperatorOutput::default()
            },
        )
        .await;
        assert!(
            output.stderr.contains("fixture partial restore failure"),
            "{output:?}"
        );
        assert!(
            !started.exists(),
            "restarted after a partial archive restore"
        );
        assert!(output.stderr.contains("gobby start"), "{output:?}");
        Ok(output)
    }

    const SIGNAL_FIXTURE: &str = "GOBBY_TEST_ARCHIVE_SIGNAL_FIXTURE";
    const SIGNAL_VERB: &str = "GOBBY_TEST_ARCHIVE_SIGNAL_VERB";

    #[tokio::test]
    async fn archive_signal_fixture() -> Result<()> {
        let Some(root) = std::env::var_os(SIGNAL_FIXTURE) else {
            return Ok(());
        };
        let root = Path::new(&root);
        let context = recovery_fixture(
            root,
            r#"
trap 'printf "child cleaned up\n" > "${0%/*}/terminated"; case "$1" in unpack) exit 1 ;; *) exit 17 ;; esac' TERM
printf '%s\n' "$$" > "${0%/*}/child-pid"
count=0
while [ "$count" -lt 200 ]; do
    /bin/sleep 0.05
    count=$((count + 1))
done
exit 98
"#,
        )?;
        let claim = claim_pid_file(&context.gobby_home.join("gobby.pid"), Role::Daemon)?
            .context("fixture daemon lock")?;
        let started = context.bin_dir.join("started");
        let terminated = context.bin_dir.join("terminated");
        let (verb, arguments) = match std::env::var(SIGNAL_VERB)?.as_str() {
            "pack" => (
                Verb::Pack,
                vec![
                    root.join("out.tar.gz").display().to_string(),
                    "--no-docker".to_owned(),
                ],
            ),
            "unpack" => (
                Verb::Unpack,
                vec![archive(root)?, "--no-postgres".to_owned()],
            ),
            verb => anyhow::bail!("unrecognized fixture verb: {verb}"),
        };
        let output = transact(
            verb,
            &arguments,
            &context,
            async |_, _, interrupt: &super::super::Interrupt| {
                interrupt.arm().expect("fixture shutdown signal handlers");
                drop(claim);
                OperatorOutput::default()
            },
            async || {
                assert!(
                    terminated.exists(),
                    "restart began before the archive child cleaned up"
                );
                fs::write(&started, b"daemon restarted").expect("record fixture start");
                OperatorOutput::default()
            },
        )
        .await;
        assert_eq!(
            output.exit,
            if verb == Verb::Unpack { 1 } else { 17 },
            "{output:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn interrupt_reaps_archive_child_before_restarting() -> Result<()> {
        for signal in ARCHIVE_SIGNALS {
            let status = interrupt_and_expect_recovery("unpack", signal).await?;
            assert!(status.success(), "{signal}: {status}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn interrupt_reaps_pack_child_before_restarting() -> Result<()> {
        for signal in ARCHIVE_SIGNALS {
            let status = interrupt_and_expect_recovery("pack", signal).await?;
            assert!(status.success(), "{signal}: {status}");
        }
        Ok(())
    }

    const ARCHIVE_SIGNALS: [&str; 3] = ["-TERM", "-INT", "-HUP"];

    async fn interrupt_and_expect_recovery(verb: &str, signal: &str) -> Result<ExitStatus> {
        let (_, module) = module_path!()
            .split_once("::")
            .context("test module path")?;
        let root = tempfile::tempdir()?;
        let bin = root.path().join("bin");
        let child_pid_file = bin.join("child-pid");
        let mut fixture = tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "--nocapture"])
            .arg(format!("{module}::archive_signal_fixture"))
            .env(SIGNAL_FIXTURE, root.path())
            .env(SIGNAL_VERB, verb)
            .kill_on_drop(true)
            .spawn()?;
        let fixture_pid = fixture.id().context("fixture process ID")?.to_string();
        let child_pid = tokio::time::timeout(REQUEST_LIMIT, async {
            loop {
                let pid = fs::read_to_string(&child_pid_file)
                    .ok()
                    .and_then(|contents| contents.strip_suffix('\n')?.parse::<u32>().ok())
                    .filter(|pid| *pid > 1);
                if let Some(pid) = pid {
                    break pid.to_string();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("fixture archive child never became ready")?;
        assert!(
            Command::new("/bin/kill")
                .args([signal, &fixture_pid])
                .status()?
                .success(),
            "could not deliver {signal} to the isolated fixture"
        );
        let status = tokio::time::timeout(REQUEST_LIMIT, fixture.wait())
            .await
            .context("archive fixture did not exit")??;
        let cleaned = bin.join("terminated").exists();
        if !cleaned {
            // On RED the fixture's archive child can outlive its parent.
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &child_pid])
                .status();
        }
        assert!(
            cleaned,
            "{signal}: archive child never completed its TERM cleanup"
        );
        assert!(
            bin.join("started").exists(),
            "{signal}: the daemon was not restarted"
        );
        Ok(status)
    }

    #[tokio::test]
    async fn dry_runs_forward_arguments_and_child_output() -> Result<()> {
        let root = tempfile::tempdir()?;
        let input = archive(root.path())?;
        let output = root.path().join("destination.tar.gz").display().to_string();
        let bin = root.path().join("bin");
        fs::create_dir(&bin)?;
        let gdaemon = bin.join("gdaemon");
        let calls = bin.join("calls");
        fs::write(
            &gdaemon,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"${0%/*}/calls\"\nprintf 'fixture stdout\\n'\nprintf 'fixture stderr\\n' >&2\nexit 17\n",
        )?;
        fs::set_permissions(gdaemon, fs::Permissions::from_mode(0o755))?;
        let context = OperatorContext {
            config_path: None,
            cwd: root.path().to_path_buf(),
            gobby_home: root.path().join("home"),
            bin_dir: bin,
            search_path: Some(root.path().join("empty-path").into_os_string()),
            session: None,
            daemon_url: Some("http://127.0.0.1:0".into()),
            cargo_target_dir: None,
        };
        let pack = [output, "--no-docker".to_owned(), "--dry-run".to_owned()];
        let unpack = [input, "--no-postgres".to_owned(), "--dry-run".to_owned()];
        let result = pack_with_admission(&pack, &context, || None).await;
        let expected = OperatorOutput {
            exit: 17,
            stdout: "fixture stdout\n".to_owned(),
            stderr: "fixture stderr\n".to_owned(),
        };
        assert_eq!(result, expected);
        assert_eq!(
            fs::read_to_string(&calls)?,
            format!("pack\n{}\n", pack.join("\n"))
        );
        let result = unpack_with_admission(&unpack, &context, || None).await;
        assert_eq!(result, expected);
        assert_eq!(
            fs::read_to_string(calls)?,
            format!("unpack\n{}\n", unpack.join("\n"))
        );
        Ok(())
    }
}
