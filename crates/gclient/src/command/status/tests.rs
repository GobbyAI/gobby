use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use gobby_core::pid_file::{claim_pid_file, read_checked_daemon, PidFileClaim, Role};
use gobby_core::process_identity::table::listening_on;
use reqwest::Url;
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator_dispatch::{run, OperatorContext};
use crate::mock_daemon::MockDaemon;

const STATUS: &str = "/api/admin/status";
const HEALTH: &str = "/api/health";
const FAILING_TOOL_TEXT: &str = "private tool diagnostic";
const FAKE_DAEMON: &str = r#"#!/bin/sh
case "$*" in
    status-read)
        [ "$GOBBY_HOME" = "${0%/bin/gdaemon}" ] || exit 90
        : > "${0%/*}/status-read.called"
        if [ -f "${0%/*}/status.json" ]; then
            exec /bin/cat "${0%/*}/status.json"
        fi
        printf '%s\n' 'private tool diagnostic'
        exit 1
        ;;
    *) exit 91 ;;
esac
"#;

struct Fixture {
    _root: TempDir,
    root: PathBuf,
    context: OperatorContext,
    port: u16,
}

impl Fixture {
    fn new(daemon_url: &str) -> Result<Self> {
        let temporary_home = tempfile::tempdir()?;
        let root = temporary_home.path().canonicalize()?;
        let gobby_home = root.join(".gobby");
        let bin_dir = gobby_home.join("bin");
        fs::create_dir_all(&bin_dir)?;
        let daemon = bin_dir.join("gdaemon");
        fs::write(&daemon, FAKE_DAEMON)?;
        fs::set_permissions(&daemon, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            _root: temporary_home,
            context: OperatorContext {
                config_path: None,
                cwd: root.clone(),
                gobby_home,
                bin_dir,
                search_path: None,
                session: None,
                daemon_url: Some(daemon_url.into()),
                cargo_target_dir: None,
            },
            root,
            port: Url::parse(daemon_url)?
                .port()
                .context("fixture port missing")?,
        })
    }

    fn configure(&self, report: Option<Value>) -> Result<()> {
        fs::write(
            self.context.gobby_home.join("bootstrap.yaml"),
            format!("api_key: operator\ndaemon_port: {}\n", self.port),
        )?;
        if let Some(report) = report {
            fs::write(
                self.context.bin_dir.join("status.json"),
                serde_json::to_vec(&report)?,
            )?;
        }
        Ok(())
    }

    fn claim_listener(&self) -> Result<PidFileClaim> {
        let pid_file = self.context.gobby_home.join("gobby.pid");
        let claim = claim_pid_file(&pid_file, Role::Daemon)?.context("fixture claim refused")?;
        let identity = read_checked_daemon(&pid_file)?.context("fixture identity unavailable")?;
        assert_eq!(
            listening_on(self.port),
            [identity.pid],
            "fixture listener ownership"
        );
        Ok(claim)
    }

    fn status_read_called(&self) -> bool {
        self.context.bin_dir.join("status-read.called").is_file()
    }

    fn executable(&self, name: &str, script: &str) -> Result<PathBuf> {
        let path = self.context.bin_dir.join(name);
        fs::write(&path, script)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }
}

async fn rendering_fixture() -> Result<(MockDaemon, PidFileClaim, Fixture)> {
    let daemon = MockDaemon::start("operator").await;
    let fixture = Fixture::new(daemon.url())?;
    fixture.configure(Some(
        json!({"schema": {"database_head": 42, "expected_head": 42}}),
    ))?;
    let claim = fixture.claim_listener()?;
    Ok((daemon, claim, fixture))
}

#[tokio::test]
async fn goldens_replay() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let fixture = Fixture::new(daemon.url())?;
    let unknown = CliGolden::load("cli_v1a_status_unknown_option")?;
    let unknown_output = run(&unknown.invocation.argv, &fixture.context).await;
    assert!(daemon.requests().is_empty());
    assert!(!fixture.status_read_called());

    daemon.shutdown().await;
    let stopped = CliGolden::load("cli_v1a_status_not_running")?;
    let stopped_output = run(&stopped.invocation.argv, &fixture.context).await;
    let stdout = stopped_output
        .stdout
        .replace(fixture.root.to_string_lossy().as_ref(), "@root:home@");

    unknown.assert_output(
        unknown_output.exit,
        &unknown_output.stdout,
        &unknown_output.stderr,
    );
    stopped.assert_output(stopped_output.exit, &stdout, &stopped_output.stderr);
    Ok(())
}

#[tokio::test]
async fn a_stopped_daemon_still_shows_hub_rows() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let fixture = Fixture::new(daemon.url())?;
    daemon.shutdown().await;
    fixture.configure(Some(json!({
        "schema": {"database_head": 42, "expected_head": 42},
        "git_hooks": {"/fixture/repo": ["pre-commit"]},
        "qdrant": {"installed": true, "healthy": true, "url": "http://127.0.0.1:16333"}
    })))?;

    let output = run(&["status".into()], &fixture.context).await;

    assert_eq!(output.exit, 0, "{output:?}");
    assert!(fixture.status_read_called());
    assert!(output.stdout.contains("Status:           Stopped"));
    assert!(output.stdout.contains("Schema:\n  Heads:"));
    assert!(output.stdout.contains("v42"));
    assert!(output.stdout.contains("Qdrant:           healthy"));
    Ok(())
}

#[tokio::test]
async fn a_failed_hub_read_keeps_the_rest() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let fixture = Fixture::new(daemon.url())?;
    daemon.shutdown().await;
    fixture.configure(None)?;

    let output = run(&["status".into()], &fixture.context).await;

    assert_eq!(output.exit, 0, "{output:?}");
    assert!(fixture.status_read_called());
    assert!(output.stdout.contains("GOBBY DAEMON STATUS"));
    assert!(output.stdout.contains("Status:           Stopped"));
    assert!(output
        .stdout
        .contains("Dependency status collection failed:"));
    assert!(!output.stdout.contains(FAILING_TOOL_TEXT));
    assert!(!output.stderr.contains(FAILING_TOOL_TEXT));
    Ok(())
}

#[tokio::test]
async fn an_unowned_listener_cannot_receive_the_operator_key() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let fixture = Fixture::new(daemon.url())?;
    fixture.configure(Some(
        json!({"schema": {"database_head": 42, "expected_head": 42}}),
    ))?;
    daemon.enqueue("GET", STATUS, 200, json!({"status": "ok"}));

    let output = run(&["status".into()], &fixture.context).await;

    assert_eq!(output.exit, 0, "{output:?}");
    assert!(daemon.requests().is_empty());
    assert!(output.stdout.contains("Status:           Stopped"));
    assert!(output.stdout.contains("Schema:\n  Heads:"));
    assert!(fixture.status_read_called());
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_failed_hub_snapshot_keeps_local_dependency_rows() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let fixture = Fixture::new(daemon.url())?;
    daemon.shutdown().await;
    let error = json!({"error": {
        "class": "hub_unavailable",
        "message": "private hub diagnostic"
    }});
    fixture.configure(Some(json!({
        "schema": error,
        "git_hooks": error,
        "embedding_provider": error,
        "config_mismatches": error,
        "postgres": error,
        "qdrant": error,
        "falkordb": error,
        "exposures": error,
        "srt": {"state": "healthy", "installed_version": "1.2.3"}
    })))?;

    let output = run(&["status".into()], &fixture.context).await;

    assert_eq!(output.exit, 0, "{output:?}");
    assert!(fixture.status_read_called());
    assert!(output
        .stdout
        .contains("Dependency status collection failed:"));
    assert!(output
        .stdout
        .contains("SRT:              1.2.3 (managed, verified)"));
    assert!(output.stdout.contains("Status:           Stopped"));
    assert!(!output.stdout.contains("private hub diagnostic"));
    assert!(!output.stderr.contains("private hub diagnostic"));
    Ok(())
}

#[tokio::test]
async fn a_stopped_daemon_labels_the_native_client_version() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let fixture = Fixture::new(daemon.url())?;
    daemon.shutdown().await;
    fixture.configure(Some(json!({})))?;

    let output = run(&["status".into()], &fixture.context).await;

    assert_eq!(output.exit, 0, "{output:?}");
    assert!(output.stdout.contains("Status:           Stopped"));
    let gobby = output
        .stdout
        .lines()
        .find(|line| line.trim_start().starts_with("gobby:"))
        .context("missing gobby version row")?;
    assert!(gobby.contains("native client"), "{gobby}");
    assert!(gobby.ends_with(env!("CARGO_PKG_VERSION")), "{gobby}");
    Ok(())
}

#[tokio::test]
async fn embedding_rows_show_local_provider_state_and_ollama_version() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let mut fixture = Fixture::new(daemon.url())?;
    daemon.shutdown().await;
    fixture.context.search_path = Some(fixture.context.bin_dir.clone().into_os_string());
    fixture.executable(
        "ollama",
        r#"#!/bin/sh
case "$1" in
    --version) printf 'ollama version 0.0.0\n';;
    list) test -f embedding-running;;
    *) exit 90;;
esac
"#,
    )?;
    fixture.executable(
        "lms",
        r#"#!/bin/sh
[ "$*" = 'server status' ] || exit 90
if [ -f embedding-running ]; then
    printf 'Server is running\n' >&2
else
    printf 'Server is not running\n' >&2
fi
"#,
    )?;

    let marker = fixture.root.join("embedding-running");
    for (provider, running, expected) in [
        ("ollama", true, "Ollama (v0.0.0)"),
        ("ollama", false, "Ollama (stopped)"),
        ("lmstudio", true, "LM Studio (running)"),
        ("lmstudio", false, "LM Studio (stopped)"),
    ] {
        if running {
            fs::write(&marker, "")?;
        } else {
            fs::remove_file(&marker)?;
        }
        fixture.configure(Some(json!({"embedding_provider": {"provider": provider}})))?;
        let output = run(&["status".into()], &fixture.context).await;
        assert_eq!(output.exit, 0, "{output:?}");
        let row = output
            .stdout
            .lines()
            .find(|line| line.trim_start().starts_with("Embeddings:"))
            .context("missing embedding service row")?;
        assert!(row.ends_with(expected), "{row}");
    }
    Ok(())
}

#[tokio::test]
async fn status_classifies_failures_without_printing_raw_diagnostics() -> Result<()> {
    let (daemon, _claim, fixture) = rendering_fixture().await?;
    let secret = "synthetic-status-private-token";
    daemon.enqueue(
        "GET",
        STATUS,
        200,
        json!({
            "provider_models": {
                "codex": {"source": "failed", "error": format!("timed out: {secret}")},
                "claude": {"source": "cache", "error": format!("sign-in refused: {secret}")},
                "agy": {"source": "failed", "error": format!("invalid response: {secret}")},
                "droid": {"source": "failed", "error": format!("not configured: {secret}")},
                "grok": {"source": "failed", "error": secret}
            },
            "postgres": {
                "available": false, "mode": "external",
                "error": format!("connection refused: {secret}")
            }
        }),
    );
    daemon.enqueue("GET", HEALTH, 200, json!({"status": "ok"}));

    let output = run(&["status".into()], &fixture.context).await;

    assert_eq!(output.exit, 0, "{output:?}");
    for reason in [
        "Provider models: codex — timed out",
        "Provider models: claude — using cache (sign-in refused)",
        "Provider models: agy — bad answer",
        "Provider models: droid — not configured",
        "Provider models: grok — other failure",
        "unavailable (external; not reachable)",
        "PostgreSQL: not reachable",
    ] {
        assert!(
            output.stdout.contains(reason),
            "missing {reason}: {output:?}"
        );
    }
    assert!(!output.stdout.contains(secret));
    assert!(!output.stderr.contains(secret));
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn status_reports_hook_drift_on_the_affected_cli_only() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let fixture = Fixture::new(daemon.url())?;
    daemon.shutdown().await;
    fixture.configure(Some(json!({})))?;
    fs::create_dir(fixture.root.join(".codex"))?;
    fs::write(
        fixture.root.join(".codex/hooks.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"command":"ghook --gobby-owned"}]}],"PreToolUse":[{"hooks":[{"command":"independent-hook"}]}]}}"#,
    )?;

    let output = run(&["status".into()], &fixture.context).await;

    assert_eq!(output.exit, 0, "{output:?}");
    let drift: Vec<_> = output
        .stdout
        .lines()
        .filter(|line| line.contains("stale hook events:"))
        .collect();
    assert_eq!(drift.len(), 1, "{output:?}");
    assert!(drift[0].trim_start().starts_with("Codex CLI:"));
    assert!(drift[0].contains("PreToolUse"));
    assert!(!drift[0].contains("SessionStart"));
    Ok(())
}

#[tokio::test]
async fn status_reports_version_timeouts_separately_from_missing_binaries() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let mut fixture = Fixture::new(daemon.url())?;
    daemon.shutdown().await;
    fixture.configure(Some(json!({})))?;
    fixture.context.search_path = Some(fixture.context.bin_dir.clone().into_os_string());
    assert!(Command::new("mkfifo")
        .arg(fixture.root.join("blocked-probe"))
        .status()?
        .success());
    for name in ["gterm", "codex"] {
        fixture.executable(name, "#!/bin/sh\nread -r result < blocked-probe\n")?;
    }
    std::fs::write(fixture.context.bin_dir.join(".gterm-version"), "9.8.7\n")?;

    let output = run(&["status".into()], &fixture.context).await;

    assert_eq!(output.exit, 0, "{output:?}");
    for (label, expected) in [
        ("gterm:", "timed out"),
        ("Codex CLI:", "timed out"),
        ("Claude Code:", "not installed"),
    ] {
        let row = output
            .stdout
            .lines()
            .find(|line| line.trim_start().starts_with(label))
            .with_context(|| format!("missing {label} row"))?;
        assert!(row.ends_with(expected), "{row}");
        if label == "gterm:" {
            assert!(row.contains("9.8.7"), "{row}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn status_distinguishes_stale_binaries_from_confirmed_builds() -> Result<()> {
    let daemon = MockDaemon::start("operator").await;
    let mut fixture = Fixture::new(daemon.url())?;
    daemon.shutdown().await;
    fixture.configure(Some(json!({})))?;
    fixture.context.search_path = Some(fixture.context.bin_dir.clone().into_os_string());
    let git = fixture.context.bin_dir.join("git");
    std::os::unix::fs::symlink("/usr/bin/git", &git)?;
    fs::write(fixture.root.join("Cargo.toml"), "[workspace]\n")?;
    for (crate_dir, package) in [
        ("gclient", "gobby-client"),
        ("gterminal", "gobby-terminal"),
        ("gcore", "gobby-core"),
    ] {
        let source = fixture.root.join("crates").join(crate_dir);
        fs::create_dir_all(&source)?;
        fs::write(
            source.join("Cargo.toml"),
            format!("[package]\nname = '{package}'\n"),
        )?;
    }
    for args in [
        &["init", "-q"][..],
        &["add", "Cargo.toml", "crates"],
        &[
            "-c",
            "user.name=Status Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture sources",
        ],
    ] {
        assert!(Command::new(&git)
            .current_dir(&fixture.root)
            .args(args)
            .status()?
            .success());
    }
    for name in ["gclient", "gterm"] {
        let binary = fixture.executable(name, "#!/bin/sh\nprintf '0.0.0-fixture\\n'\n")?;
        let old = fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1));
        fs::OpenOptions::new()
            .write(true)
            .open(binary)?
            .set_times(old)?;
    }

    let output = run(&["status".into()], &fixture.context).await;
    assert_eq!(output.exit, 0, "{output:?}");
    assert_eq!(
        output
            .stdout
            .matches("[stale: rebuild and install]")
            .count(),
        2,
        "{output:?}"
    );

    for name in ["gclient", "gterm"] {
        fs::write(
            fixture
                .context
                .bin_dir
                .join(format!(".{name}-source-sha256")),
            "fixture",
        )?;
    }
    let confirmed = run(&["status".into()], &fixture.context).await;
    assert_eq!(confirmed.exit, 0, "{confirmed:?}");
    assert!(!confirmed.stdout.contains("[stale: rebuild and install]"));
    Ok(())
}

#[tokio::test]
async fn render_cases_match_python() -> Result<()> {
    let (daemon, _claim, fixture) = rendering_fixture().await?;
    let arguments = ["status".into()];

    daemon.enqueue(
        "GET",
        STATUS,
        200,
        json!({"process": {"memory_rss_mb": 23.5, "cpu_percent": 0.0}, "agents": {"running": 2}}),
    );
    daemon.enqueue("GET", HEALTH, 200, json!({"status": "ok"}));
    let healthy = run(&arguments, &fixture.context).await;
    assert_eq!(healthy.exit, 0, "{healthy:?}");
    assert!(healthy
        .stdout
        .contains("Memory:           23.5 MB | CPU: 0.0%"));
    assert!(healthy.stdout.contains("Agents:           2 running"));
    assert!(!healthy.stdout.contains("Daemon control plane:"));
    daemon.shutdown().await;

    let (daemon, _claim, fixture) = rendering_fixture().await?;
    daemon.enqueue(
        "GET",
        STATUS,
        200,
        json!({"degraded_services": ["fixture\nservice\x1b[31m"]}),
    );
    daemon.enqueue("GET", HEALTH, 200, json!({"status": "degraded"}));
    let degraded = run(&arguments, &fixture.context).await;
    assert!(degraded
        .stdout
        .contains(r"Degraded service: fixture\nservice\u{1b}[31m"));
    daemon.shutdown().await;

    let (daemon, _claim, fixture) = rendering_fixture().await?;
    daemon.enqueue(
        "GET",
        STATUS,
        503,
        json!({"detail": "private HTTP diagnostic"}),
    );
    daemon.enqueue("GET", HEALTH, 503, json!({"status": "unavailable"}));
    let refused = run(&arguments, &fixture.context).await;
    assert_eq!(refused.exit, 0, "{refused:?}");
    assert!(refused.stdout.contains("Daemon control plane:"));
    assert!(refused.stdout.contains("HTTP 503"));
    assert!(!refused.stdout.contains("private HTTP diagnostic"));
    assert!(!refused.stderr.contains("private HTTP diagnostic"));
    daemon.shutdown().await;
    Ok(())
}
