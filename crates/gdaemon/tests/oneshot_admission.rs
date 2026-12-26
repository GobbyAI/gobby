//! Which callers the one-shot subcommands admit.

#[cfg(unix)]
mod managed_services {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use assert_cmd::Command;
    use clap::Parser as _;
    use gobby_daemon::oneshot::managed_services::{Options, run_admitted};

    const MARKERS: [&str; 4] = [
        "GOBBY_AGENT_RUN_ID",
        "GOBBY_MANAGED_EXECUTION_ID",
        "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
        "GOBBY_AGENT_API_TOKEN",
    ];
    const UNPROVEN: &str = "spawned_agent_refused: no spawn marker and no readable operator \
                            credential; daemon activation follows the configured owner";

    #[derive(clap::Parser)]
    struct Line {
        #[command(flatten)]
        options: Options,
    }

    #[test]
    fn managed_services_refuse_a_seat() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let called = root.path().join("called");
        let docker = root.path().join("docker");
        fs::write(
            &docker,
            // No program but this one is on the PATH that the subcommand gets.
            format!("#!/bin/sh\n: > '{}'\n", called.display()),
        )?;
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755))?;
        Command::new(&docker)
            .env("PATH", root.path())
            .assert()
            .success();
        assert!(called.exists(), "a launched docker leaves its mark");
        fs::remove_file(&called)?;
        let home = root.path().join("home");
        fs::create_dir(&home)?;
        let assets = root.path().to_str().expect("a UTF-8 path");
        let actions: [&[&str]; 4] = [
            &["start", "--assets", assets],
            &["stop", "--assets", assets],
            &["refusal"],
            &["environment-check", "--assets", assets],
        ];

        for action in actions {
            for marker in MARKERS {
                let mut command = Command::cargo_bin("gdaemon")?;
                for name in MARKERS {
                    command.env_remove(name);
                }
                let output = command
                    .arg("managed-services")
                    .args(action)
                    .env(marker, "fixture-marker")
                    .env("PATH", root.path())
                    .env("GOBBY_HOME", &home)
                    // Admission itself must refuse, so the docker guard is off.
                    .env("GOBBY_TEST_PROTECT", "0")
                    .timeout(Duration::from_secs(30))
                    .output()?;
                let stderr = String::from_utf8(output.stderr)?;
                assert_eq!(
                    output.status.code(),
                    Some(1),
                    "{action:?} {marker}: {stderr}"
                );
                assert!(
                    stderr.contains("spawned_agent_refused: spawned agents may not stop or start"),
                    "{action:?} {marker}: {stderr}"
                );
                assert!(output.stdout.is_empty(), "{action:?} {marker}");
            }

            // An unmarked caller without the operator credential. In production the account's
            // real home decides that, so the answer is given here at the dispatch seam.
            let line = Line::try_parse_from(["managed-services"].iter().chain(action))?;
            assert_eq!(run_admitted(line.options, |_| Some(UNPROVEN)), 1);
        }
        assert!(
            !called.exists(),
            "a refused caller reached a docker process"
        );
        assert_eq!(
            fs::read_dir(&home)?.count(),
            0,
            "a refused caller wrote a file"
        );
        Ok(())
    }
}
