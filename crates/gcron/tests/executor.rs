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
        failure.output,
        r#"{"message": "failed", "status": "ERROR"}"#
    );
    assert_eq!(failure.error.as_deref(), Some("failed"));
    let text = r#"{"ok":false,"error":"bad"}"#;
    let failure = normalize_handler_result(json!(text));
    assert_eq!(failure.status, RunStatus::Failed);
    assert_eq!(failure.output, text);
    assert_eq!(failure.error.as_deref(), Some("bad"));
    let success = normalize_handler_result(json!("ordinary output"));
    assert_eq!(success.status, RunStatus::Completed);
    assert_eq!(success.output, "ordinary output");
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
        let default = Duration::from_secs(1_440);
        let normal = run_shell(
            &json!({"command": "/bin/sh", "args": ["-c", "printf '%s:' \"$1\"; printf 'stderr' >&2; exit 7", "fixture", "literal;argument"], "cwd": root.path()}),
            default,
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
        assert_eq!(normal.action.output, "literal;argument:stderr");
        assert_eq!(
            normal.action.error.as_deref(),
            Some("Command exited with code 7: literal;argument:stderr")
        );

        let timed_out = run_shell(
            &json!({"command": "/bin/sh", "args": ["-c", "trap '' TERM; printf '%s' \"$$\"; exec /bin/sleep 30"], "timeout_seconds": 1}),
            default,
            &files,
            Uuid::new_v4(),
            go,
        ).await.context("owned timeout must return after reaping and capturing output")?;
        assert_eq!(timed_out.action.status, RunStatus::Failed);
        assert!(
            timed_out
                .action
                .error
                .as_deref()
                .is_some_and(|error| error.contains("timed out"))
        );
        let pid: u32 = timed_out
            .action
            .output
            .parse()
            .context("owned fixture child PID")?;
        assert_reaped(pid)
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
        let run = run_shell(
            &config,
            Duration::from_secs(1_440),
            &files,
            Uuid::new_v4(),
            go,
        );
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
    async fn shell_output_budget_is_durable_and_utf8_safe() -> Result<()> {
        let (root, files) = output_root()?;
        let (_stop, go) = watch::channel(false);
        let raw = b"head\xff\x00tail";
        std::fs::write(root.path().join("fixture"), raw)?;
        let shell = run_shell(
            &json!({"command": "/bin/cat", "args": ["fixture"], "cwd": root.path()}),
            Duration::from_secs(1_440),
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
        assert_eq!(shell.action.output, "head\u{fffd}\0tail");
        assert!(!shell.capture.truncated);
        assert_eq!(shell.capture.bytes_seen, raw.len() as u64);
        assert_eq!(
            std::fs::read(root.path().join(&shell.capture.reference))?,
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
            Duration::from_secs(1_440),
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
            ["a".repeat(half - 1), "b".repeat(half - 1)].concat()
        );
        assert_eq!(
            std::fs::read(root.path().join(&shell.capture.reference))?,
            raw
        );
        Ok(())
    }
}
