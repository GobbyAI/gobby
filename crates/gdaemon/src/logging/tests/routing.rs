use std::fmt;
use std::process::Command;
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

use gobby_core::json::{Json, PYTHON, dumps};
#[cfg(unix)]
use gobby_core::route_family::BoxFut;
use gobby_core::telemetry::{SampleValue, Telemetry, names::LOGGING_RECORDS_TOTAL};
#[cfg(unix)]
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        cli_claim::{
            ClaimDecision, Claimant, CliClaimStore, ProcessLiveness, StartupPin, TerminalOwner,
            decide_cli_claim,
        },
        coordinator::StartupKey,
    },
};
use tracing::dispatcher::with_default;

use super::*;
use crate::logging::classify::{Surface, parser_cli, primary_file_name, surface_for_target};

/// Set in the child process of the pre-configuration test.
const PRE_CONFIG_CHILD: &str = "GOBBY_LOGGING_TEST_PRE_CONFIG_CHILD";

/// The files of the six primary surfaces that hold `message`.
fn holders(dir: &Path, message: &str) -> Vec<&'static str> {
    PRIMARY_FILES
        .iter()
        .copied()
        .filter(|name| read(dir, name).contains(message))
        .collect()
}

/// The `logging_records_total` count for one surface and severity.
fn record_count(surface: &str, severity: &str) -> u64 {
    Telemetry::global()
        .snapshot()
        .into_iter()
        .filter(|sample| sample.name == LOGGING_RECORDS_TOTAL)
        .filter(|sample| {
            sample.labels.contains(&("surface", surface.to_owned()))
                && sample.labels.contains(&("severity", severity.to_owned()))
        })
        .map(|sample| match sample.value {
            SampleValue::Counter(count) => count,
            _ => 0,
        })
        .sum()
}

#[test]
fn each_target_routes_to_one_primary_file() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, _handle) = routed(settings_in(dir.path()));

    with_default(&dispatch, || {
        tracing::info!(target: "gobby.hooks", "record for hooks");
        tracing::info!(target: "gobby.ai.text_generation", "record for llm");
        tracing::info!(target: "gobby.mcp", "record for mcp");
        tracing::info!(target: "gobby.scheduler", "record for automation");
        tracing::info!(target: "gobby.nodes.registry", "record for daemon");
        tracing::info!(target: "gobby.hooksx", "record whose prefix is not a segment");
    });

    let expected = [
        ("record for hooks", "hooks.log"),
        ("record for llm", "llm.log"),
        ("record for mcp", "mcp.log"),
        ("record for automation", "automation.log"),
        ("record for daemon", "daemon.log"),
        ("record whose prefix is not a segment", "daemon.log"),
    ];
    for (message, file) in expected {
        assert_eq!(holders(dir.path(), message), vec![file], "{message}");
    }
}

#[test]
fn non_gobby_targets_are_not_recorded() {
    assert_eq!(surface_for_target("deadpool.postgres"), None);
    assert_eq!(surface_for_target("hyper_util::client::legacy"), None);
    assert_eq!(surface_for_target("gobbyx.daemon"), None);

    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, _handle) = routed(settings_in(dir.path()));
    {
        let _counted = counted_warnings();
        with_default(&dispatch, || {
            tracing::warn!(target: "deadpool.postgres", "dependency pool warning");
            tracing::warn!(target: "hyper_util::client::legacy", "dependency client warning");
            tracing::warn!(target: "gobby.daemon", "daemon warning");
        });
    }

    let written: String = files_under(dir.path())
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap_or_default())
        .collect();
    assert!(written.contains("daemon warning"), "{written}");
    assert!(!written.contains("dependency pool warning"), "{written}");
    assert!(!written.contains("dependency client warning"), "{written}");
}

#[test]
fn surface_table_matches_python_namespaces() {
    let table = [
        ("gobby.rule_allow_audit", Surface::AllowAudit),
        ("gobby.rule_allow_audit.x", Surface::AllowAudit),
        ("gobby.hooks", Surface::Hooks),
        ("gobby.hooks.ingress", Surface::Hooks),
        ("gobby.hooksx", Surface::Daemon),
        ("gobby.ai.text_generation", Surface::Llm),
        ("gobby.ai.text_generation.x", Surface::Llm),
        ("gobby.ai", Surface::Daemon),
        ("gobby.mcp", Surface::Mcp),
        ("gobby.mcp_proxy", Surface::Mcp),
        ("gobby.mcp_proxy.x", Surface::Mcp),
        ("gobby.servers.routes.mcp", Surface::Mcp),
        ("gobby.servers.routes.mcp.x", Surface::Mcp),
        ("gobby.servers.routes", Surface::Daemon),
        ("gobby.scheduler", Surface::Automation),
        ("gobby.system_automation", Surface::Automation),
        ("gobby.workflows", Surface::Daemon),
        ("gobby.workflows.pipeline", Surface::Automation),
        ("gobby.workflows.pipeline_executor", Surface::Automation),
        ("gobby.workflows.pipeline_heartbeat", Surface::Automation),
        ("gobby.workflows.pipelinex", Surface::Daemon),
        ("gobby.parser_error.codex", Surface::Parser),
        ("gobby.daemon", Surface::Daemon),
        ("gobby", Surface::Daemon),
    ];
    let classified: Vec<(&str, Option<Surface>)> = table
        .iter()
        .map(|(target, _)| (*target, surface_for_target(target)))
        .collect();
    let expected: Vec<(&str, Option<Surface>)> = table
        .iter()
        .map(|(target, surface)| (*target, Some(*surface)))
        .collect();
    assert_eq!(classified, expected);

    let files = [
        (Surface::Daemon, "daemon.log"),
        (Surface::Hooks, "hooks.log"),
        (Surface::Llm, "llm.log"),
        (Surface::Mcp, "mcp.log"),
        (Surface::Automation, "automation.log"),
        (Surface::AllowAudit, "rule-allow-audit.jsonl"),
    ];
    for (surface, file) in files {
        assert_eq!(primary_file_name(surface), file, "{surface:?}");
    }
}

#[test]
fn warn_and_above_reach_errors_log_and_info_does_not() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, _handle) = routed(settings_in(dir.path()));

    {
        let _counted = counted_warnings();
        with_default(&dispatch, || {
            tracing::info!(target: "gobby.hooks", "hooks info record");
            tracing::warn!(target: "gobby.hooks", "hooks warning record");
            tracing::error!(target: "gobby.hooks", "hooks error record");
        });
    }

    let hooks = read(dir.path(), "hooks.log");
    let errors = read(dir.path(), "errors.log");
    for message in [
        "hooks info record",
        "hooks warning record",
        "hooks error record",
    ] {
        assert!(
            hooks.contains(message),
            "{message} missing from hooks.log: {hooks}"
        );
    }
    assert!(errors.contains("hooks warning record"), "{errors}");
    assert!(errors.contains("hooks error record"), "{errors}");
    assert!(!errors.contains("hooks info record"), "{errors}");
}

#[test]
fn pipeline_guard_refused_warning_stays_out_of_errors_log() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, _handle) = routed(settings_in(dir.path()));

    with_default(&dispatch, || {
        tracing::warn!(
            target: "gobby.workflows.pipeline",
            pipeline_guard_refused = true,
            "guard refused warning"
        );
        tracing::error!(
            target: "gobby.workflows.pipeline",
            pipeline_guard_refused = true,
            "guard refused error"
        );
    });

    let automation = read(dir.path(), "automation.log");
    let errors = read(dir.path(), "errors.log");
    assert!(automation.contains("guard refused warning"), "{automation}");
    assert!(automation.contains("guard refused error"), "{automation}");
    assert!(errors.contains("guard refused error"), "{errors}");
    assert!(!errors.contains("guard refused warning"), "{errors}");
}

#[test]
fn parser_target_writes_message_only_at_info_regardless_of_level() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let settings = LogSettings {
        level: Level::Warning,
        ..settings_in(dir.path())
    };
    let (dispatch, _handle) = routed(settings);

    {
        let _counted = counted_warnings();
        with_default(&dispatch, || {
            tracing::info!(target: "gobby.parser_error.codex", "raw parser line");
            tracing::warn!(target: "gobby.parser_error.codex", "parser warning line");
        });
    }

    assert_eq!(
        read(dir.path(), "codex-parser-error.log"),
        "raw parser line\nparser warning line\n"
    );
    let daemon = read(dir.path(), "daemon.log");
    assert!(!daemon.contains("raw parser line"), "{daemon}");
    assert!(!daemon.contains("parser warning line"), "{daemon}");
    let errors = read(dir.path(), "errors.log");
    assert!(errors.contains("parser warning line"), "{errors}");
    assert!(!errors.contains("raw parser line"), "{errors}");
}

#[test]
fn parser_cli_name_rejects_path_separators() {
    assert_eq!(parser_cli("gobby.parser_error.codex"), Some("codex"));
    assert_eq!(
        parser_cli("gobby.parser_error.claude-code_2"),
        Some("claude-code_2")
    );
    for rejected in [
        "gobby.parser_error.../etc",
        "gobby.parser_error.a/b",
        "gobby.parser_error.a.b",
        "gobby.parser_error.Codex",
        "gobby.parser_error.",
    ] {
        assert_eq!(parser_cli(rejected), None, "{rejected}");
    }

    let root = tempfile::tempdir().expect("temporary root");
    let logs = root.path().join("logs");
    let (dispatch, _handle) = routed(settings_in(&logs));
    {
        // The warning about the rejected name is a daemon WARNING record.
        let _counted = counted_warnings();
        with_default(&dispatch, || {
            tracing::info!(target: "gobby.parser_error.../etc", "escape attempt");
        });
    }

    let daemon = read(&logs, "daemon.log");
    assert!(daemon.contains("escape attempt"), "{daemon}");
    assert!(
        daemon
            .lines()
            .any(|line| line.contains("WARNING") && line.contains("parser")),
        "no warning about the rejected parser name: {daemon}"
    );
    let outside: Vec<PathBuf> = files_under(root.path())
        .into_iter()
        .filter(|path| !path.starts_with(&logs))
        .collect();
    assert_eq!(outside, Vec::<PathBuf>::new());
    let parser_files: Vec<PathBuf> = files_under(root.path())
        .into_iter()
        .filter(|path| path.to_string_lossy().ends_with("-parser-error.log"))
        .collect();
    assert_eq!(parser_files, Vec::<PathBuf>::new());
}

#[test]
fn records_before_config_go_to_stderr_verbatim_and_create_no_file() {
    if std::env::var_os(PRE_CONFIG_CHILD).is_some() {
        // Child: only the pre-configuration sink is installed.
        install_pre_config();
        tracing::warn!(target: "gobby.daemon", "early warning line");
        tracing::info!(target: "gobby.hooks", "early info line");
        return;
    }

    let home = tempfile::tempdir().expect("temporary gobby home");
    let logs = home.path().join("logs");
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .args([
            "--exact",
            "logging::tests::routing::records_before_config_go_to_stderr_verbatim_and_create_no_file",
            "--nocapture",
        ])
        .env(PRE_CONFIG_CHILD, "1")
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_LOGGING_DIR", &logs)
        .output()
        .expect("child test runs");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert!(lines.contains(&"early warning line"), "{stderr}");
    assert!(lines.contains(&"early info line"), "{stderr}");
    assert!(
        !logs.exists(),
        "the pre-configuration sink created {}",
        logs.display()
    );
}

#[cfg(unix)]
struct NoTerminal;

#[cfg(unix)]
impl CliClaimStore for NoTerminal {
    fn live_terminal<'a>(
        &'a self,
        _: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<TerminalOwner>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn startup_pin<'a>(
        &'a self,
        _: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupPin>, DispatchError>> {
        panic!("no CLI to pin")
    }

    fn own_expired_terminal<'a>(
        &'a self,
        _: StartupKey<'a>,
        _: StartupPin,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        panic!("no CLI to revive")
    }

    fn take_over<'a>(
        &'a self,
        _: StartupKey<'a>,
        _: &'a TerminalOwner,
        _: StartupPin,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        panic!("no CLI to take over")
    }
}

#[cfg(unix)]
impl ProcessLiveness for NoTerminal {
    fn is_dead(&self, _: u32, _: Option<f64>) -> bool {
        panic!("no CLI whose liveness can be checked")
    }
}

#[cfg(unix)]
fn assert_family_warning<F: std::future::Future<Output = ()>>(
    test: &str,
    message: &str,
    excluded: &[&str],
    exercise: impl FnOnce(std::path::PathBuf) -> F,
) {
    const CHILD_HOME: &str = "GOBBY_LOGGING_TEST_FAMILY_CHILD_HOME";
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        let home = std::path::PathBuf::from(home);
        install_pre_config();
        activate(settings_in(&home.join("logs")), None).expect("activate log routes");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fixture runtime")
            .block_on(exercise(home));
        return;
    }

    let home = tempfile::tempdir().expect("isolated logging home");
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .args(["--exact", test, "--nocapture"])
        .current_dir(home.path())
        .env(CHILD_HOME, home.path())
        .output()
        .expect("child test runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for file in ["daemon.log", "errors.log"] {
        let log = read(&home.path().join("logs"), file);
        assert_eq!(log.matches(message).count(), 1, "{message} in {file}");
        for &text in excluded {
            assert!(!log.contains(text), "{text} reached {file}");
        }
    }
}

#[cfg(unix)]
#[test]
fn project_files_home_warning_reaches_daemon_logs() {
    assert_family_warning(
        "logging::tests::routing::project_files_home_warning_reaches_daemon_logs",
        "USER.md refused: files_home is not configured",
        &[],
        |home| async move {
            assert_eq!(
                gobby_projects::user_document::read_user_profile(&home).await,
                Err("files_home is missing".to_owned())
            );
        },
    );
}

#[cfg(unix)]
async fn exercise_memory_restore_warning(
    home: std::path::PathBuf,
) -> Result<usize, gobby_memory::BackupFixtureError> {
    use gobby_core::family::{ContextParts, Extensions, FamilyContext};
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_core::route_family::RouteFamily;
    use gobby_memory::MemoryFamily;

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("isolated fixture endpoint");
    let address = listener.local_addr().expect("fixture address");
    let pool = Pool::build(
        &format!("postgresql://fixture@{address}/fixture?sslmode=disable"),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-memory-log-fixture".into(),
            acquire_timeout: std::time::Duration::from_secs(2),
        },
    )
    .expect("construct the fixture pool");
    let unbound = FamilyContext::unconfigured();
    let context = FamilyContext::new(ContextParts {
        publisher: unbound.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(std::sync::Arc::new(pool)),
        config: unbound.subscribe_config(),
        home: home.clone(),
        degraded: Default::default(),
        config_publisher: unbound.config_publisher(),
        startup: None,
        extensions: Extensions::new(),
    });
    let memory = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&memory, &context)
        .await
        .expect("start isolated memory fixture");
    memory
        .restore_file_fixture(&home.join("missing-log-fixture-backup.jsonl"))
        .await
}

#[cfg(unix)]
#[test]
fn memory_restore_warning_reaches_daemon_logs() {
    assert_family_warning(
        "logging::tests::routing::memory_restore_warning_reaches_daemon_logs",
        "Memory backup restore failed",
        &["missing-log-fixture-backup.jsonl"],
        |home| async {
            assert_eq!(
                exercise_memory_restore_warning(home).await,
                Err(gobby_memory::BackupFixtureError::Failed)
            );
        },
    );
}

#[cfg(unix)]
#[test]
fn code_graph_adoption_warning_reaches_daemon_logs() {
    const MALFORMED: &str = "untrusted-graph-project-marker";
    assert_family_warning(
        "logging::tests::routing::code_graph_adoption_warning_reaches_daemon_logs",
        "Skipped 1 graph project id(s) that are not canonical UUIDs",
        &[MALFORMED],
        |_| async {
            tokio::task::spawn_blocking(|| {
                use gobby_code::node::hub::job_maintenance::adopt_unknown_graph_projects;
                use gobby_test_support::database::start_run_database;
                use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

                let url = database_url_for_tests().expect("isolated test hub URL");
                let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
                    .expect("verify isolated test hub");
                let database = start_run_database(&guard).expect("isolated run database");
                let mut conn =
                    gobby_core::postgres::connect_readwrite_without_grant(database.url())
                        .expect("connect to isolated run database");
                let adopted = adopt_unknown_graph_projects(&mut conn, &[MALFORMED.to_owned()]);
                drop(conn);
                database.teardown().expect("drop isolated run database");
                assert!(
                    adopted
                        .expect("ignore the malformed graph project ID")
                        .is_empty()
                );
            })
            .await
            .expect("complete graph project adoption");
        },
    );
}

#[cfg(unix)]
#[test]
fn code_index_breaker_warning_reaches_daemon_logs() {
    const NAME: &str = "Vector sync";
    const OPERATION: &str = "vector sync";
    assert_family_warning(
        "logging::tests::routing::code_index_breaker_warning_reaches_daemon_logs",
        "Vector sync breaker open (1 consecutive transport failures): pausing vector sync for 30s",
        &[],
        |_| async {
            use gobby_codeindex::jobs::breaker::{BreakerLimits, BreakerState, SyncCircuitBreaker};

            let limits = BreakerLimits {
                failure_threshold: 1,
                ..BreakerLimits::default()
            };
            let mut breaker =
                SyncCircuitBreaker::new(NAME, "embedding endpoint", OPERATION, limits);
            breaker.record_failure();
            assert_eq!(breaker.state(), BreakerState::Open);
        },
    );
}

#[cfg(unix)]
#[test]
fn only_named_workflow_warnings_reach_daemon_logs() {
    assert_eq!(surface_for_target("gobby.workflows"), Some(Surface::Daemon));
    assert_eq!(surface_for_target("gobby_workflows::engine"), None);
    assert_family_warning(
        "logging::tests::routing::only_named_workflow_warnings_reach_daemon_logs",
        "named workflow fixture warning",
        &["crate workflow fixture warning"],
        |_| async {
            tracing::warn!(target: "gobby.workflows", "named workflow fixture warning");
            tracing::warn!(target: "gobby_workflows::engine", "crate workflow fixture warning");
        },
    );
}

#[cfg(unix)]
#[test]
fn process_routes_native_warnings_and_preserves_exclusions() {
    use gobby_workflows::event::SessionSource;
    use std::ffi::OsString;

    const CHILD_LOGS: &str = "GOBBY_LOGGING_TEST_NATIVE_CHILD_LOGS";
    const DAEMON_WARNING: &str = "agent workspace backup failed";
    const INGRESS_WARNING: &str = "Could not read the hub machine id for a node hook route";
    const TERMINAL_WARNING: &str = "terminal control fixture warning";
    const ID_TAIL: &str = "oversized-external-id-tail-marker";
    if let Some(dir) = std::env::var_os(CHILD_LOGS) {
        install_pre_config();
        tracing::warn!("native warning before activation");
        activate(settings_in(Path::new(&dir)), None).expect("activate log routes");
        assert!(gobby_core::vite_process::stop(
            &gobby_core::vite_process::StopRequest {
                home: Path::new(&dir),
                web_dir: None,
                environment: &[(OsString::from("GOBBY_TEST_PROTECT"), OsString::from("1"))]
                    .into_iter()
                    .collect(),
                quiet: false,
            }
        ));

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fixture runtime")
            .block_on(async {
                let workspace = tempfile::tempdir().expect("fixture workspace");
                std::fs::create_dir(workspace.path().join("invalid project"))
                    .expect("invalid workspace project directory fixture");
                crate::agent_workspace_maintenance::run_workspace_cron(workspace.path())
                    .await
                    .expect("workspace scan");
                let response = gobby_ingress::node_hooks::serve(
                    &gobby_core::family::FamilyContext::unconfigured(),
                    axum::http::Request::new(axum::body::Body::empty()),
                )
                .await;
                assert_eq!(
                    response.status(),
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR
                );
                let external_id = format!("fixture-{}-{ID_TAIL}", "x".repeat(2048));
                let decision = decide_cli_claim(
                    &NoTerminal,
                    &NoTerminal,
                    None,
                    Some(Claimant::NoCli),
                    StartupKey {
                        machine_id: "fixture-machine",
                        source: SessionSource::Codex,
                        external_id: &external_id,
                    },
                    true,
                )
                .await
                .expect("fixture CLI claim reaches the unproven path");
                assert!(matches!(decision, ClaimDecision::Unproven));
            });

        tracing::error!(target: "gdaemon::native_logging_test", "native fixture error");
        tracing::warn!(target: "gobby_terminal::host::control", "{TERMINAL_WARNING}");
        tracing::warn!(
            detail = "before\nfixture line break",
            "native fixture escapes fields"
        );
        tracing::info!("native fixture info");
        tracing::warn!(target: "gobby_ingress_extra::fixture", "near-prefix fixture warning");
        tracing::warn!(target: "gobby_foreign::library", "foreign fixture warning");
        tracing::warn!(target: "async_imap::client", "direct IMAP fixture warning");
        tracing::warn!(target: "tungstenite::protocol", "direct WebSocket fixture warning");
        tracing::warn!(target: "tokio_tungstenite::compat", "direct async WebSocket fixture warning");
        tracing::event!(target: "gobby.daemon", tracing::Level::WARN, {
            log.target = "async_imap::client", message = "bridged IMAP fixture warning"
        });
        tracing::event!(target: "gobby.daemon", tracing::Level::WARN, {
            log.target = "tungstenite::protocol", message = "bridged WebSocket fixture warning"
        });
        tracing::event!(target: "gobby.daemon", tracing::Level::WARN, {
            log.target = "tokio_tungstenite::compat", message = "bridged async WebSocket fixture warning"
        });
        tracing::warn!(target: "gobby.hooks.fixture", "dotted fixture warning");
        return;
    }

    let home = tempfile::tempdir().expect("isolated logging home");
    let logs = home.path().join("logs");
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .args([
            "--exact",
            "logging::tests::routing::process_routes_native_warnings_and_preserves_exclusions",
            "--nocapture",
        ])
        .current_dir(home.path())
        .env(CHILD_LOGS, &logs)
        .output()
        .expect("child test runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("native warning before activation"));

    let daemon = read(&logs, "daemon.log");
    let errors = read(&logs, "errors.log");
    let hooks = read(&logs, "hooks.log");
    for message in [
        DAEMON_WARNING,
        INGRESS_WARNING,
        TERMINAL_WARNING,
        "native fixture error",
        "stop_ui_server called during test - skipping",
    ] {
        assert_eq!(
            daemon.matches(message).count(),
            1,
            "{message} in daemon.log"
        );
        assert_eq!(
            errors.matches(message).count(),
            1,
            "{message} in errors.log"
        );
    }
    assert_eq!(hooks.matches("dotted fixture warning").count(), 1);
    assert_eq!(errors.matches("dotted fixture warning").count(), 1);
    assert!(!daemon.contains("dotted fixture warning"));
    assert!(daemon.contains("Hook mints nothing: its parent is missing or not inspectable"));
    assert!(
        daemon
            .lines()
            .any(|line| line.contains(r"before\nfixture line break")
                && line.contains("native fixture escapes fields"))
    );
    for excluded in [
        "native warning before activation",
        "native fixture info",
        "near-prefix fixture warning",
        "foreign fixture warning",
        "IMAP fixture warning",
        "WebSocket fixture warning",
        ID_TAIL,
    ] {
        assert!(
            files_under(&logs)
                .iter()
                .all(|path| !std::fs::read_to_string(path)
                    .unwrap_or_default()
                    .contains(excluded)),
            "{excluded} reached a log",
        );
    }
}

#[test]
fn llm_surface_rotates_on_llm_keys_only() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let settings = LogSettings {
        max_size_mb: 1,
        backup_count: 2,
        llm_max_size_mb: 4,
        llm_backup_count: 2,
        ..settings_in(dir.path())
    };
    let (dispatch, _handle) = routed(settings);
    let large = large_message('d');

    with_default(&dispatch, || {
        for _ in 0..2 {
            tracing::info!(target: "gobby.nodes.registry", "{large}");
            tracing::info!(target: "gobby.ai.text_generation", "{large}");
        }
    });

    assert!(
        exists(dir.path(), "daemon.log.1"),
        "daemon.log did not rotate at 1 MB"
    );
    assert!(
        !exists(dir.path(), "llm.log.1"),
        "llm.log rotated on the daemon keys"
    );
    let llm = read(dir.path(), "llm.log");
    assert!(llm.len() > 2 * MIB, "llm.log holds {} bytes", llm.len());
}

#[test]
fn text_line_and_json_fields_match_python_layout() {
    let record = Record {
        time: "2026-11-19T10:00:00".to_owned(),
        level: Level::Warning,
        target: "gobby.hooks".to_owned(),
        module: "ingress".to_owned(),
        message: "message".to_owned(),
        extras: vec![("k".to_owned(), "v".to_owned())],
    };
    assert_eq!(
        format_text(&record),
        "2026-11-19 10:00:00 - WARNING  - hooks - message | k=v"
    );
    let expected_json = r#"{"time": "2026-11-19T10:00:00", "level": "WARNING", "name": "gobby.hooks", "module": "ingress", "message": "message", "k": "v"}"#;
    assert_eq!(format_json(&record), Ok(expected_json.to_owned()));
    let same_object = Json::Object(
        [
            ("time", "2026-11-19T10:00:00"),
            ("level", "WARNING"),
            ("name", "gobby.hooks"),
            ("module", "ingress"),
            ("message", "message"),
            ("k", "v"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), Json::Str(value.to_owned())))
        .collect(),
    );
    assert_eq!(format_json(&record), dumps(&same_object, PYTHON));

    // A message cannot forge a second line.
    let forged = Record {
        message: "first\r\n2026-01-01 00:00:00 - ERROR    - daemon - forged\u{1}\u{7f}".to_owned(),
        ..record
    };
    let line = format_text(&forged);
    assert!(line.contains(r"first\r\n2026-01-01"), "{line:?}");
    assert!(!line.chars().any(char::is_control), "{line:?}");

    // Through the layer, with the real clock and source module.
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, _handle) = routed(settings_in(dir.path()));
    {
        let _counted = counted_warnings();
        with_default(&dispatch, || {
            tracing::warn!(target: "gobby.hooks", k = "v", "message");
        });
    }
    let text_line = fancy_regex::Regex::new(
        r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} - WARNING  - hooks - message \| k=v$",
    )
    .expect("pattern compiles");
    let hooks = read(dir.path(), "hooks.log");
    let lines: Vec<&str> = hooks.lines().collect();
    assert_eq!(lines.len(), 1, "{hooks}");
    assert_eq!(text_line.is_match(lines[0]).ok(), Some(true), "{hooks}");

    let json_dir = tempfile::tempdir().expect("temporary logs directory");
    let settings = LogSettings {
        format: Format::Json,
        ..settings_in(json_dir.path())
    };
    let (dispatch, _handle) = routed(settings);
    {
        let _counted = counted_warnings();
        with_default(&dispatch, || {
            tracing::warn!(target: "gobby.hooks", k = "v", "message");
        });
    }
    let hooks = read(json_dir.path(), "hooks.log");
    let lines: Vec<&str> = hooks.lines().collect();
    assert_eq!(lines.len(), 1, "{hooks}");
    let parsed: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(lines[0]).unwrap_or_default();
    let keys: Vec<&str> = parsed.keys().map(String::as_str).collect();
    assert_eq!(keys, ["time", "level", "name", "module", "message", "k"]);
    assert_eq!(parsed["level"], "WARNING");
    assert_eq!(parsed["name"], "gobby.hooks");
    assert_eq!(parsed["module"], "routing");
    assert_eq!(parsed["message"], "message");
    let time = fancy_regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}$")
        .expect("pattern compiles");
    let stamp = parsed["time"].as_str().unwrap_or_default();
    assert_eq!(time.is_match(stamp).ok(), Some(true), "{stamp}");
}

#[test]
fn warn_and_above_count_once_per_source_record() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, _handle) = routed(settings_in(dir.path()));
    // No other hooks warning reaches the process registry between the two reads.
    let _counted = counted_warnings();
    let warnings_before = record_count("hooks", "WARNING");
    let infos_before = record_count("hooks", "INFO");

    with_default(&dispatch, || {
        // This record lands in hooks.log and errors.log, and counts once.
        tracing::warn!(target: "gobby.hooks", "counted warning");
        tracing::info!(target: "gobby.hooks", "uncounted info");
    });

    assert_eq!(record_count("hooks", "WARNING"), warnings_before + 1);
    assert_eq!(record_count("hooks", "INFO"), infos_before);
}

#[test]
fn a_rejected_parser_name_counts_only_its_source_record() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, _handle) = routed(settings_in(dir.path()));
    let _counted = counted_warnings();
    let daemon_before = record_count("daemon", "WARNING");
    let parser_before = record_count("parser", "WARNING");

    with_default(&dispatch, || {
        // Each writes a WARNING about its name into daemon.log, which is not a source
        // record and is not counted.
        tracing::info!(target: "gobby.parser_error.a/b", "info with a rejected name");
        tracing::warn!(target: "gobby.parser_error.a/b", "warning with a rejected name");
    });

    let daemon = read(dir.path(), "daemon.log");
    assert_eq!(
        daemon
            .lines()
            .filter(|line| line.contains("is not a plain file name"))
            .count(),
        2,
        "{daemon}"
    );
    assert_eq!(record_count("daemon", "WARNING"), daemon_before);
    assert_eq!(record_count("parser", "WARNING"), parser_before + 1);
}

/// A field whose formatting says it started, then waits until it is released.
struct HeldWhileFormatted {
    started: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl fmt::Debug for HeldWhileFormatted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let _ = self
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(());
        // Bounded, so a test that failed before releasing does not hang this thread.
        let _ = self
            .release
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_timeout(Duration::from_secs(20));
        formatter.write_str("held field")
    }
}

#[test]
fn a_record_formatted_while_the_floor_rises_is_held_to_the_new_floor() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, handle) = routed(settings_in(dir.path()));
    let _counted = counted_warnings();
    let warnings_before = record_count("hooks", "WARNING");
    let (started, formatting) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let field = HeldWhileFormatted {
        started: Mutex::new(started),
        release: Mutex::new(released),
    };

    let emitter = std::thread::spawn(move || {
        with_default(&dispatch, || {
            tracing::warn!(target: "gobby.hooks", held = ?field, "warning formatted across the change");
        });
    });
    formatting
        .recv_timeout(Duration::from_secs(20))
        .expect("the record passed the WARNING floor and began formatting");
    handle.replace_settings(LogSettings {
        level: Level::Error,
        ..settings_in(dir.path())
    });
    release.send(()).expect("the formatting thread waits");
    emitter.join().expect("the emitting thread finishes");

    let message = "warning formatted across the change";
    assert_eq!(
        holders(dir.path(), message),
        Vec::<&str>::new(),
        "a record below the floor in force when it is written reached a primary file"
    );
    assert!(
        !read(dir.path(), "errors.log").contains(message),
        "a record below the floor in force when it is written reached errors.log"
    );
    assert_eq!(
        record_count("hooks", "WARNING"),
        warnings_before,
        "a record below the floor in force when it is written was counted"
    );
}

#[test]
fn allow_audit_target_writes_rule_allow_audit_jsonl() {
    let dir = tempfile::tempdir().expect("temporary logs directory");
    let (dispatch, _handle) = routed(settings_in(dir.path()));

    with_default(&dispatch, || {
        tracing::info!(target: "gobby.rule_allow_audit", "allow audit entry");
    });

    assert_eq!(
        holders(dir.path(), "allow audit entry"),
        vec!["rule-allow-audit.jsonl"]
    );
}
