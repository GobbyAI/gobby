use std::time::Duration;

use anyhow::Result;
use gobby_cron::executor::{action_timeout, normalize_handler_result};
use gobby_cron::model::RunStatus;
use serde_json::json;

#[test]
fn inline_results_match_python() -> Result<()> {
    let default = Duration::from_secs(1_440);
    assert_eq!(action_timeout(None, default)?, default);
    assert_eq!(action_timeout(Some(&json!(null)), default)?, default);
    assert_eq!(
        action_timeout(Some(&json!(1.25)), default)?,
        Duration::from_millis(1_250)
    );
    for invalid in [json!(false), json!(0), json!(-1), json!("3")] {
        assert!(action_timeout(Some(&invalid), default).is_err());
    }

    let failure = normalize_handler_result(json!({"status": "ERROR", "message": "failed"}));
    assert_eq!(failure.status, RunStatus::Failed);
    assert_eq!(
        failure.output.as_deref(),
        Some(r#"{"message": "failed", "status": "ERROR"}"#)
    );
    assert_eq!(failure.error.as_deref(), Some("failed"));
    let text = r#"{"ok":false,"error":"bad"}"#;
    let failure = normalize_handler_result(json!(text));
    assert_eq!(failure.status, RunStatus::Failed);
    assert_eq!(failure.output.as_deref(), Some(text));
    assert_eq!(failure.error.as_deref(), Some("bad"));
    let success = normalize_handler_result(json!("ordinary output"));
    assert_eq!(success.status, RunStatus::Completed);
    assert_eq!(success.output.as_deref(), Some("ordinary output"));
    assert_eq!(success.error, None);
    Ok(())
}

#[cfg(unix)]
mod unix {
    use super::*;
    use anyhow::Context;
    use gobby_core::files_home::FilesHome;
    use gobby_cron::executor::run_shell;
    use gobby_cron::output_files::OutputFiles;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use tokio::sync::watch;
    use uuid::Uuid;

    fn output_root() -> Result<(tempfile::TempDir, OutputFiles)> {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let files = OutputFiles::new(FilesHome::hold(root.path())?);
        Ok((root, files))
    }

    fn assert_reaped(pid: u32) -> Result<()> {
        assert!(pid > 1);
        assert!(
            !std::process::Command::new("/bin/kill")
                .args(["-0", &pid.to_string()])
                .output()?
                .status
                .success(),
            "owned child {pid} must be gone before the executor returns"
        );
        Ok(())
    }

    #[tokio::test]
    async fn shell_actions_are_bounded_and_reaped() -> Result<()> {
        let (root, files) = output_root()?;
        let (_stop, go) = watch::channel(false);
        let normal = run_shell(
            &json!({"command": "/bin/sh", "args": ["-c", "printf '%s:' \"$1\"; printf 'stderr' >&2; exit 7", "fixture", "literal;argument"], "cwd": root.path()}),
            &files,
            Uuid::new_v4(),
            go.clone(),
        ).await;
        assert!(
            normal.is_ok(),
            "ordinary shell exit must return captured output: {normal:?}"
        );
        let normal = normal?;
        assert_eq!(normal.action.status, RunStatus::Failed);
        assert_eq!(
            normal.action.output.as_deref(),
            Some("literal;argument:stderr")
        );
        assert_eq!(
            normal.action.error.as_deref(),
            Some("Command exited with code 7: literal;argument:stderr")
        );

        let timed_out = run_shell(
            &json!({"command": "/bin/sh", "args": ["-c", "trap '' TERM; printf '%s' \"$$\"; exec /bin/sleep 30"], "timeout_seconds": 1}),
            &files,
            Uuid::new_v4(),
            go,
        ).await.context("owned timeout must return after reaping and capturing output")?;
        assert_eq!(timed_out.action.status, RunStatus::Failed);
        assert_eq!(
            timed_out.action.error.as_deref(),
            Some("Shell command timed out after 1s")
        );
        assert_eq!(timed_out.action.output, None);
        let pid: u32 = std::fs::read_to_string(root.path().join(timed_out.capture.reference))?
            .parse()
            .context("owned fixture child PID")?;
        assert_reaped(pid)
    }

    #[tokio::test]
    async fn shell_does_not_inherit_daemon_credentials() -> Result<()> {
        if std::env::var_os("CRON_ISOLATION_PROBE").is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "unix::shell_does_not_inherit_daemon_credentials"])
                .env("CRON_ISOLATION_PROBE", "1")
                .env("DATABASE_URL", "synthetic")
                .env("GOBBY_API_KEY", "synthetic")
                .env("GOBBY_DAEMON_TOKEN", "synthetic")
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        assert_eq!(std::env::var("DATABASE_URL")?, "synthetic");
        assert_eq!(std::env::var("GOBBY_API_KEY")?, "synthetic");
        assert_eq!(std::env::var("GOBBY_DAEMON_TOKEN")?, "synthetic");
        let (_root, files) = output_root()?;
        let (_stop, go) = watch::channel(false);
        let config = json!({"command": "/bin/sh", "args": ["-c",
            "test -z \"${DATABASE_URL+x}${GOBBY_API_KEY+x}${GOBBY_DAEMON_TOKEN+x}\""]});
        let result = run_shell(&config, &files, Uuid::new_v4(), go).await?;
        assert_eq!(result.action.status, RunStatus::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn shell_cancellation_reaps_owned_process() -> Result<()> {
        let (root, files) = output_root()?;
        let (stop, go) = watch::channel(false);
        let marker = root.path().join("owned-pid");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&marker)
                .status()?
                .success()
        );
        let fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&marker)?;
        let mut wake_reader = fifo.try_clone()?;
        let config = json!({"command": "/bin/sh", "args": ["-c", "trap '' TERM; printf '%s\\n' \"$$\" > \"$1\"; exec /bin/sleep 30", "fixture", marker]});
        let run = run_shell(&config, &files, Uuid::new_v4(), go);
        tokio::pin!(run);
        let mut started = tokio::task::spawn_blocking(move || -> Result<String> {
            let mut pid = String::new();
            BufReader::new(fifo).read_line(&mut pid)?;
            Ok(pid)
        });
        let pid = tokio::select! {
            result = &mut run => {
                wake_reader.write_all(b"\n")?;
                started.await??;
                panic!("executor returned before starting its fixture: {result:?}");
            }
            pid = &mut started => pid??.trim().parse::<u32>()?,
        };
        stop.send(true)?;
        let cancelled = run
            .await
            .expect_err("lease cancellation must not finish the run");
        assert_eq!(cancelled.message(), "cron_shell_cancelled");
        assert_reaped(pid)
    }

    #[tokio::test]
    async fn shell_timeout_values_match_python() -> Result<()> {
        let (_root, files) = output_root()?;
        let (_stop, go) = watch::channel(false);
        for (seconds, expected) in [
            (json!(0), "Shell command timed out after 0s"),
            (json!(-1), "Shell command timed out after -1s"),
            (
                serde_json::from_str("-100000000000000000000")?,
                "Shell command timed out after -1e+20s",
            ),
            (json!(false), "Shell command timed out after Falses"),
            (json!(true), "Shell command timed out after Trues"),
            (
                json!("1"),
                "'<=' not supported between instances of 'str' and 'int'",
            ),
        ] {
            let config =
                json!({"command": "/bin/sleep", "args": ["2"], "timeout_seconds": seconds});
            let result = run_shell(&config, &files, Uuid::new_v4(), go.clone()).await?;
            assert_eq!(result.action.status, RunStatus::Failed, "{seconds}");
            assert_eq!(result.action.error.as_deref(), Some(expected), "{seconds}");
            assert_eq!(result.action.output, None, "{seconds}");
        }
        let config = json!({"command": "/bin/echo", "args": ["done"], "timeout_seconds": null});
        let result = run_shell(&config, &files, Uuid::new_v4(), go).await?;
        assert_eq!(result.action.status, RunStatus::Completed);
        assert_eq!(result.action.error, None);
        assert_eq!(result.action.output.as_deref(), Some("done\n"));
        Ok(())
    }

    #[tokio::test]
    async fn shell_json_failure_uses_whole_raw_output_and_python_error_precedence() -> Result<()> {
        let (root, files) = output_root()?;
        let (_stop, go) = watch::channel(false);
        let fixture = root.path().join("fixture");
        let command = json!({"command": "/bin/cat", "args": ["fixture"], "cwd": root.path()});
        let limit_integer = "9".repeat(4300);
        let limit_error = format!(r#""error":{limit_integer}"#);
        let limit_nested_error = format!(r#""error":{{"key":[-{limit_integer}]}}"#);
        let limit_nested_repr = format!("{{'key': [-{limit_integer}]}}");
        let sample_cases = [
            (r#""error":"text""#, "text"),
            (r#""error":true"#, "True"),
            (r#""error":123"#, "123"),
            (r#""error":18446744073709551617"#, "18446744073709551617"),
            (limit_error.as_str(), limit_integer.as_str()),
            (limit_nested_error.as_str(), limit_nested_repr.as_str()),
            (r#""error":NaN"#, "nan"),
            (r#""error":1e400"#, "inf"),
            (
                r#""error":[Infinity,-Infinity,"ninf"]"#,
                "[inf, -inf, 'ninf']",
            ),
            (r#""error":{"key":[1,false]}"#, "{'key': [1, False]}"),
            (r#""error":[null,"text"]"#, "[None, 'text']"),
            (r#""error":null"#, "fallback"),
            (r#""error":false"#, "fallback"),
            (r#""error":0"#, "fallback"),
            (r#""error":-0"#, "fallback"),
            (r#""error":[-0]"#, "[0]"),
            (r#""error":0.0"#, "fallback"),
            (r#""error":"""#, "fallback"),
            (r#""error":[ ]"#, "fallback"),
            (r#""error":{ }"#, "fallback"),
            (r#""error":"first","error":"last""#, "last"),
            (r#""error":"a\u0000b""#, "a\u{fffd}b"),
            (r#""error":["a\u0000b"]"#, r"['a\x00b']"),
        ];
        for padding in ["x".repeat(1_048_576), String::new()] {
            for (fields, expected) in sample_cases {
                let raw = format!(
                    r#"{{"ok":false,"padding":"{padding}","message":"fallback",{fields}}}"#
                );
                std::fs::write(&fixture, &raw)?;
                let shell = run_shell(&command, &files, Uuid::new_v4(), go.clone()).await?;
                assert_eq!(shell.action.status, RunStatus::Failed, "{fields}");
                assert_eq!(shell.action.error.as_deref(), Some(expected), "{fields}");
                assert_eq!(shell.capture.truncated, !padding.is_empty());
                assert_eq!(
                    std::fs::read(root.path().join(shell.capture.reference))?,
                    raw.as_bytes()
                );
            }
        }
        let raw = format!(
            r#"{{"status":"error","error":"{}","message":"unused"}}"#,
            "x".repeat(1_048_576)
        );
        std::fs::write(&fixture, &raw)?;
        let shell = run_shell(&command, &files, Uuid::new_v4(), go).await?;
        assert_eq!(shell.action.status, RunStatus::Failed);
        assert!(shell.capture.truncated);
        assert!(shell.action.output.is_some());
        assert_eq!(
            shell.action.error.as_deref(),
            shell.action.output.as_deref()
        );
        Ok(())
    }

    #[tokio::test]
    async fn oversized_numeric_error_uses_python_truthiness() -> Result<()> {
        // 2^-1075 written as a normalized decimal mantissa without the point.
        let midpoint = concat!(
            "2470328229206232720882843964341106861825299013071623822127928412503377536351",
            "0437593264991818081799618989828234772285886546332835517796989819938739800539",
            "0939063150356595155702263922908583924491051844359318028499365361525003193704",
            "5767824921936562366986365848075700158576926990370631192827955855133292783433",
            "8409351978015531246597263579574622766465272827220056374006485499977096599470",
            "4540208281662262378573934507363390079677619305775067401763246736009689513405",
            "3553745851666113422376667860416215968046191446729184030053005753084904876539",
            "1711386591646239524912623653881879636239373280423891018672348497668235089863",
            "3885879256283027559956575244555072551893136908362547791869486679949683240497",
            "05821028513185451396213837722826145437693412532098591327667236328125",
        );
        let (root, files) = output_root()?;
        let (_stop, go) = watch::channel(false);
        let fixture = root.path().join("fixture");
        let command = json!({"command": "/bin/cat", "args": ["fixture"], "cwd": root.path()});
        let zeros = "0".repeat(1_048_576);
        let nines = "9".repeat(zeros.len());
        let midpoint = format!("{}.{}", &midpoint[..1], &midpoint[1..]);
        let below_midpoint = midpoint.strip_suffix('5').context("midpoint last digit")?;
        for (kind, token, winning) in [
            ("underflow", format!("0.1{zeros}e-999"), false),
            (
                "leading zeros",
                format!("0.{zeros}1e{}", zeros.len() + 1),
                true,
            ),
            ("integer places", format!("1{zeros}e-{}", zeros.len()), true),
            ("positive exponent", format!("1e{nines}"), true),
            ("negative exponent", format!("1e-{nines}"), false),
            ("midpoint", format!("{midpoint}{zeros}e-324"), false),
            ("above midpoint", format!("{midpoint}{zeros}1e-324"), true),
            (
                "below midpoint",
                format!("{below_midpoint}4{zeros}e-324"),
                false,
            ),
            ("negative zero", format!("-0.{zeros}"), false),
            ("negative tiny", format!("-0.1{zeros}e-321"), true),
        ] {
            let raw = format!(r#"{{"ok":false,"error":{token},"message":"fallback"}}"#);
            std::fs::write(&fixture, &raw)?;
            let shell = run_shell(&command, &files, Uuid::new_v4(), go.clone()).await?;
            assert_eq!(shell.action.status, RunStatus::Failed, "{kind}");
            assert!(shell.capture.truncated, "{kind}");
            let expected = if winning {
                shell.action.output.as_deref().context("bounded output")?
            } else {
                "fallback"
            };
            assert!(
                shell.action.error.as_deref() == Some(expected),
                "{kind}: expected error/message precedence"
            );
        }
        let raw = format!(r#"{{"ok":false,"error":1{zeros},"message":"fallback"}}"#);
        std::fs::write(&fixture, &raw)?;
        let shell = run_shell(&command, &files, Uuid::new_v4(), go).await?;
        assert_eq!(shell.action.status, RunStatus::Failed);
        assert!(shell.capture.truncated);
        assert_eq!(shell.action.output, None);
        assert_eq!(
            shell.action.error,
            Some(format!(
                "Exceeds the limit (4300 digits) for integer string conversion: value has {} digits; use sys.set_int_max_str_digits() to increase the limit",
                zeros.len() + 1,
            ))
        );
        Ok(())
    }

    #[tokio::test]
    async fn shell_json_applies_cpython_integer_limit_to_nested_values() -> Result<()> {
        let (root, files) = output_root()?;
        let (_stop, go) = watch::channel(false);
        let fixture = root.path().join("fixture");
        let command = json!({"command": "/bin/cat", "args": ["fixture"], "cwd": root.path()});
        let at_limit = "1".repeat(4_300);
        let above_limit = format!("{at_limit}1");
        for padding in [String::new(), "x".repeat(1_048_576)] {
            for (number, expected) in [
                (at_limit.clone(), RunStatus::Completed),
                (format!("-{at_limit}"), RunStatus::Completed),
                (above_limit.clone(), RunStatus::Failed),
                (format!("-{above_limit}"), RunStatus::Failed),
                (format!("{above_limit}.0"), RunStatus::Completed),
                (format!("{above_limit}e1"), RunStatus::Completed),
            ] {
                let raw = format!(r#"{{"nested":{{"list":[{number}]}},"padding":"{padding}"}}"#);
                std::fs::write(&fixture, &raw)?;
                let shell = run_shell(&command, &files, Uuid::new_v4(), go.clone()).await?;
                assert_eq!(
                    shell.action.status,
                    expected,
                    "numeric token length {}",
                    number.len()
                );
                if expected == RunStatus::Failed {
                    assert_eq!(shell.action.output, None);
                    assert_eq!(
                        shell.action.error.as_deref(),
                        Some(
                            "Exceeds the limit (4300 digits) for integer string conversion: value has 4301 digits; use sys.set_int_max_str_digits() to increase the limit"
                        )
                    );
                } else {
                    assert!(shell.action.output.is_some());
                    assert_eq!(shell.action.error, None);
                }
                assert_eq!(shell.capture.bytes_seen, raw.len() as u64);
                assert_eq!(
                    std::fs::read(root.path().join(shell.capture.reference))?,
                    raw.as_bytes()
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn shell_output_budget_is_durable_and_utf8_safe() -> Result<()> {
        let (root, files) = output_root()?;
        let (_stop, go) = watch::channel(false);
        let raw = b"head\xff\x00tail";
        std::fs::write(root.path().join("fixture"), raw)?;
        let shell = run_shell(
            &json!({"command": "/bin/cat", "args": ["fixture"], "cwd": root.path()}),
            &files,
            Uuid::new_v4(),
            go.clone(),
        )
        .await;
        assert!(
            shell.is_ok(),
            "small non-UTF-8 output must be captured durably: {shell:?}"
        );
        let shell = shell?;
        assert_eq!(
            shell.action.output.as_deref(),
            Some("head\u{fffd}\u{fffd}tail")
        );
        assert!(!shell.capture.truncated);
        assert_eq!(shell.capture.bytes_seen, raw.len() as u64);
        assert_eq!(
            std::fs::read(root.path().join(&shell.capture.reference))?,
            raw
        );

        let failed = run_shell(
            &json!({"command": "/bin/sh", "args": ["-c", "cat fixture; exit 7"], "cwd": root.path()}),
            &files,
            Uuid::new_v4(),
            go.clone(),
        )
        .await?;
        assert_eq!(failed.action.status, RunStatus::Failed);
        assert_eq!(failed.action.output, shell.action.output);
        assert_eq!(
            failed.action.error.as_deref(),
            Some("Command exited with code 7: head\u{fffd}\u{fffd}tail")
        );
        assert_eq!(
            std::fs::read(root.path().join(&failed.capture.reference))?,
            raw
        );

        let half = 524_288;
        let raw = [
            vec![b'a'; half - 1],
            "€".as_bytes().to_vec(),
            vec![b'x'; 30],
            "€".as_bytes().to_vec(),
            vec![b'b'; half - 1],
        ]
        .concat();
        std::fs::write(root.path().join("fixture"), &raw)?;
        let shell = run_shell(
            &json!({"command": "/bin/cat", "args": ["fixture"], "cwd": root.path()}),
            &files,
            Uuid::new_v4(),
            go,
        )
        .await
        .context("overflowing output must be captured durably")?;
        assert_eq!(shell.action.status, RunStatus::Completed);
        assert!(shell.capture.truncated);
        assert_eq!(shell.capture.bytes_seen, raw.len() as u64);
        assert_eq!(
            shell.action.output,
            Some(["a".repeat(half - 1), "b".repeat(half - 1)].concat())
        );
        assert_eq!(
            std::fs::read(root.path().join(&shell.capture.reference))?,
            raw
        );
        Ok(())
    }
}
