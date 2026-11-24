//! This node's Tailscale MagicDNS name, read for the `/mcp` admitted hosts.
//!
//! A port of `node_dns_name` in src/gobby/ui_exposure.py (218-220) with the
//! `_read_node_info` checks (464 onward) and the `_run_json` command read
//! (534 onward). The command path is injected, so no test runs the real
//! `tailscale`. The child inherits this process's environment, as Python's
//! call passes no `env=`. Every failure answers none and logs one warning,
//! as `_admitted_mcp_hosts` in src/gobby/servers/app_factory.py does.

use std::path::Path;
use std::time::Duration;

/// The deadline of `tailscale status --json`, Python's `_READ_TIMEOUT_SECONDS`.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs `<command> status --json` under `timeout` and returns `Self.DNSName`
/// without its trailing dots, or none with a warning on any failure.
pub fn node_name(command: &Path, timeout: Duration) -> Option<String> {
    // Red stub: plan commit 6 implements the read.
    let _ = (command, timeout);
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::{READ_TIMEOUT, node_name};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, Once};
    use std::time::{Duration, Instant};

    const TARGET: &str = "gobby_core::tailscale";
    const WARN_PREFIX: &str =
        "WARN: /mcp exposure host not admitted; Tailscale node name unavailable: ";
    const FIXTURE_TIMEOUT: Duration = Duration::from_secs(10);

    /// This module's log records, as `LEVEL: message`.
    struct CaptureLogger {
        records: Mutex<Vec<String>>,
    }

    static LOGGER: CaptureLogger = CaptureLogger {
        records: Mutex::new(Vec::new()),
    };
    static LOGGER_INIT: Once = Once::new();

    impl log::Log for CaptureLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target() == TARGET
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.records
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(format!("{}: {}", record.level(), record.args()));
            }
        }

        fn flush(&self) {}
    }

    /// Runs `f` and returns what this module logged.
    fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
        LOGGER_INIT.call_once(|| {
            // nextest runs each test in its own process, so this logger is the process's only one.
            let _ = log::set_logger(&LOGGER);
            log::set_max_level(log::LevelFilter::Trace);
        });
        let take = || {
            std::mem::take(
                &mut *LOGGER
                    .records
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )
        };
        take();
        let result = f();
        (result, take())
    }

    fn warning(reason: &str) -> Vec<String> {
        vec![format!("{WARN_PREFIX}{reason}")]
    }

    /// A read that answered `name` and logged nothing.
    fn found(name: &str) -> (Option<String>, Vec<String>) {
        (Some(name.to_string()), Vec::new())
    }

    /// A fake `tailscale` that answers only `status --json`, writing `stdout`
    /// and `stderr` and exiting with `code`.
    struct FakeTailscale {
        dir: tempfile::TempDir,
    }

    impl FakeTailscale {
        fn new(stdout: &[u8], stderr: &str, code: i32) -> Self {
            let dir = tempfile::tempdir().expect("fixture dir");
            std::fs::write(dir.path().join("stdout"), stdout).expect("fixture stdout");
            std::fs::write(dir.path().join("stderr"), stderr).expect("fixture stderr");
            let body = format!(
                "if [ \"$#\" -ne 2 ] || [ \"$1\" != status ] || [ \"$2\" != --json ]; then\n\
                 \x20 echo \"unexpected argv: $*\" >&2\n\
                 \x20 exit 64\n\
                 fi\n\
                 cat \"{dir}/stdout\"\n\
                 cat \"{dir}/stderr\" >&2\n\
                 exit {code}\n",
                dir = dir.path().display(),
            );
            write_script(dir.path(), &body);
            Self { dir }
        }

        fn answering(status: &serde_json::Value) -> Self {
            Self::new(status.to_string().as_bytes(), "", 0)
        }

        /// A fake whose whole body is `body`, run by /bin/sh.
        fn script(body: &str) -> Self {
            let dir = tempfile::tempdir().expect("fixture dir");
            write_script(dir.path(), body);
            Self { dir }
        }

        fn command(&self) -> PathBuf {
            self.dir.path().join("tailscale")
        }
    }

    fn write_script(dir: &Path, body: &str) {
        let path = dir.join("tailscale");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("fixture script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("fixture script mode");
    }

    fn running(dns_name: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "BackendState": "Running",
            "CurrentTailnet": {"MagicDNSEnabled": true},
            "Self": {"DNSName": dns_name},
        })
    }

    fn read(fake: &FakeTailscale) -> (Option<String>, Vec<String>) {
        capture_logs(|| node_name(&fake.command(), FIXTURE_TIMEOUT))
    }

    #[test]
    fn node_name_strips_the_trailing_dot_of_self_dns_name() {
        let fake = FakeTailscale::answering(&running("node-a.tailnet-fixture.ts.net.".into()));

        assert_eq!(read(&fake), found("node-a.tailnet-fixture.ts.net"));
    }

    #[test]
    fn node_name_keeps_a_name_without_a_trailing_dot_and_strips_every_trailing_dot() {
        let plain = FakeTailscale::answering(&running("node-b.tailnet-fixture.ts.net".into()));
        let dotted = FakeTailscale::answering(&running("node-c.tailnet-fixture.ts.net..".into()));

        assert_eq!(
            (read(&plain), read(&dotted)),
            (
                found("node-b.tailnet-fixture.ts.net"),
                found("node-c.tailnet-fixture.ts.net"),
            )
        );
    }

    #[test]
    fn node_name_accepts_an_absent_or_null_magic_dns_flag() {
        let absent = FakeTailscale::answering(&serde_json::json!({
            "BackendState": "Running",
            "CurrentTailnet": {},
            "Self": {"DNSName": "node-d.tailnet-fixture.ts.net."},
        }));
        let null = FakeTailscale::answering(&serde_json::json!({
            "BackendState": "Running",
            "CurrentTailnet": {"MagicDNSEnabled": null},
            "Self": {"DNSName": "node-e.tailnet-fixture.ts.net."},
        }));

        assert_eq!(
            (read(&absent), read(&null)),
            (
                found("node-d.tailnet-fixture.ts.net"),
                found("node-e.tailnet-fixture.ts.net"),
            )
        );
    }

    #[test]
    fn node_name_drains_a_status_larger_than_a_pipe_buffer() {
        let mut status = running("node-f.tailnet-fixture.ts.net.".into());
        status["Peer"] = serde_json::json!({"fixture-peer": "p".repeat(256 * 1024)});
        let fake = FakeTailscale::answering(&status);

        assert_eq!(read(&fake), found("node-f.tailnet-fixture.ts.net"));
    }

    #[test]
    fn node_name_child_inherits_this_process_environment() {
        let home = std::env::var("HOME").expect("HOME is set for the test process");
        let fake = FakeTailscale::script(
            "printf '{\"BackendState\":\"Running\",\"CurrentTailnet\":{},\
             \"Self\":{\"DNSName\":\"inherited-%s.\"}}' \"$HOME\"\n",
        );

        assert_eq!(read(&fake), (Some(format!("inherited-{home}")), Vec::new()));
    }

    #[test]
    fn node_name_is_none_with_a_warning_for_each_malformed_status() {
        let cases: Vec<(serde_json::Value, &str)> = vec![
            (
                serde_json::json!({"CurrentTailnet": {}, "Self": {"DNSName": "n."}}),
                "Tailscale backend is not running",
            ),
            (
                serde_json::json!({
                    "BackendState": "NeedsLogin",
                    "CurrentTailnet": {},
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale backend is not running",
            ),
            (
                serde_json::json!({"BackendState": "Running", "Self": {"DNSName": "n."}}),
                "Tailscale CurrentTailnet state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": null,
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale CurrentTailnet state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": ["fixture"],
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale CurrentTailnet state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": {"MagicDNSEnabled": false},
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale MagicDNS is disabled",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": {"MagicDNSEnabled": 1},
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale MagicDNS state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": {"MagicDNSEnabled": "yes"},
                    "Self": {"DNSName": "n."},
                }),
                "Tailscale MagicDNS state is malformed",
            ),
            (
                serde_json::json!({"BackendState": "Running", "CurrentTailnet": {}}),
                "Tailscale Self state is malformed",
            ),
            (
                serde_json::json!({
                    "BackendState": "Running",
                    "CurrentTailnet": {},
                    "Self": "node-g.tailnet-fixture.ts.net.",
                }),
                "Tailscale Self state is malformed",
            ),
            (
                serde_json::json!({"BackendState": "Running", "CurrentTailnet": {}, "Self": {}}),
                "Tailscale status is missing this node's MagicDNS name",
            ),
            (
                running(serde_json::json!(7)),
                "Tailscale status is missing this node's MagicDNS name",
            ),
            (
                running("".into()),
                "Tailscale status is missing this node's MagicDNS name",
            ),
            (
                running(".".into()),
                "Tailscale status is missing this node's MagicDNS name",
            ),
        ];

        let observed: Vec<_> = cases
            .iter()
            .map(|(status, _)| read(&FakeTailscale::answering(status)))
            .collect();
        let expected: Vec<_> = cases
            .iter()
            .map(|(_, reason)| (None, warning(reason)))
            .collect();
        assert_eq!(observed, expected);
    }

    #[test]
    fn node_name_is_none_with_a_warning_for_each_command_failure() {
        let valid = running("node-h.tailnet-fixture.ts.net.".into()).to_string();
        let cases: Vec<(FakeTailscale, String)> = vec![
            (
                FakeTailscale::new(b"", "not logged in\n", 1),
                "tailscale command failed: not logged in".to_string(),
            ),
            (
                FakeTailscale::new(b"  fixture stdout detail \n", "", 2),
                "tailscale command failed: fixture stdout detail".to_string(),
            ),
            (
                FakeTailscale::new(b"", "", 3),
                "tailscale command failed: unknown error".to_string(),
            ),
            (
                FakeTailscale::new(valid.as_bytes(), "", 1),
                format!("tailscale command failed: {valid}"),
            ),
            (
                FakeTailscale::new(b"not json", "", 0),
                "tailscale returned malformed JSON".to_string(),
            ),
            (
                FakeTailscale::new(b"[]", "", 0),
                "tailscale returned malformed JSON".to_string(),
            ),
            (
                FakeTailscale::new(b"\xff\xfe", "", 0),
                "tailscale returned malformed JSON".to_string(),
            ),
        ];

        let observed: Vec<_> = cases.iter().map(|(fake, _)| read(fake)).collect();
        let expected: Vec<_> = cases
            .iter()
            .map(|(_, reason)| (None, warning(reason)))
            .collect();
        assert_eq!(observed, expected);
    }

    #[test]
    fn node_name_is_none_with_a_warning_when_the_executable_is_missing() {
        let dir = tempfile::tempdir().expect("fixture dir");
        let missing = dir.path().join("tailscale");

        assert_eq!(
            capture_logs(|| node_name(&missing, FIXTURE_TIMEOUT)),
            (None, warning("tailscale executable was not found"))
        );
    }

    #[test]
    fn node_name_is_none_with_a_warning_when_the_command_cannot_start() {
        let fake = FakeTailscale::answering(&running("node-i.tailnet-fixture.ts.net.".into()));
        std::fs::set_permissions(fake.command(), std::fs::Permissions::from_mode(0o644))
            .expect("fixture script mode");

        let (result, warnings) = read(&fake);
        let prefix = format!("{WARN_PREFIX}tailscale command failed: ");
        assert_eq!(
            (
                result,
                warnings.len(),
                warnings.first().map(|line| line.starts_with(&prefix))
            ),
            (None, 1, Some(true)),
            "warnings: {warnings:?}"
        );
    }

    #[test]
    fn node_name_stops_at_its_deadline_with_a_warning() {
        // `exec` makes the sleeping process the child itself, so a kill leaves no
        // grandchild holding the output pipe open.
        let fake = FakeTailscale::script("exec sleep 30\n");
        let started = Instant::now();

        let observed = capture_logs(|| node_name(&fake.command(), Duration::from_millis(200)));
        let elapsed = started.elapsed();

        assert_eq!(
            (observed, elapsed < Duration::from_secs(5), READ_TIMEOUT),
            (
                (None, warning("tailscale command timed out")),
                true,
                Duration::from_secs(5)
            ),
            "elapsed: {elapsed:?}"
        );
    }
}
