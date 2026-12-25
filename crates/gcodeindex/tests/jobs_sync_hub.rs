//! The sync worker's production adapters: one classification vector per Python stderr case
//! (gcode_errors.py:223-293, sync_worker.py:85-102, :756-766), redaction, root expansion,
//! and the `gcode` child run against fake binaries. No hub, no daemon.

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use gobby_code::node::hub::job_sync::SyncHub;
use gobby_codeindex::jobs::sync::{
    FailureKind, ProjectionFailure, Projector, StoreError, SyncStore,
};
use gobby_codeindex::jobs::sync_hub::{
    GcodeCliProjector, HubSyncStore, check_success, classify, expand_root, redact,
};
#[cfg(unix)]
use gobby_codeindex::jobs::sync_hub::{STDERR_CAP, STDOUT_CAP};
use gobby_core::child::ProviderEnvironment;
use gobby_core::installed_set::{native_bin_dir, native_bin_name};

const SECRET_URL: &str =
    "postgresql://gobby:hunter2@127.0.0.1:1/gobby?sslmode=disable&api_key=sk-live-77";
const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";

fn kind(failure: &ProjectionFailure) -> (FailureKind, bool) {
    (failure.kind.clone(), failure.transient_text)
}

fn command() -> (FailureKind, bool) {
    (FailureKind::Command, false)
}

fn transient_command() -> (FailureKind, bool) {
    (FailureKind::Command, true)
}

fn assert_no_secret(text: &str) {
    for secret in ["hunter2", "sk-live-77", "gobby:"] {
        assert!(
            !text.contains(secret),
            "secret {secret:?} leaked into {text:?}"
        );
    }
}

// Busy: exit 3 with busy files and no completed file (gcode_errors.py:229-241).

#[test]
fn busy_is_exit_three_with_busy_files_and_nothing_completed() {
    let stdout =
        r#"{"success":false,"status":"busy","completed_files":[],"busy_files":["src/a.rs"]}"#;

    assert_eq!(kind(&classify(3, stdout, "")), (FailureKind::Busy, false));
}

#[test]
fn exit_three_with_a_completed_file_or_no_busy_file_is_a_command_failure() {
    let partial = r#"{"completed_files":["src/b.rs"],"busy_files":["src/a.rs"]}"#;
    let none_busy = r#"{"completed_files":[],"busy_files":[]}"#;

    assert_eq!(kind(&classify(3, partial, "")), command());
    assert_eq!(kind(&classify(3, none_busy, "")), command());
    assert_eq!(kind(&classify(3, "not json", "")), command());
}

#[test]
fn busy_output_under_another_exit_status_is_a_command_failure() {
    let stdout = r#"{"completed_files":[],"busy_files":["src/a.rs"]}"#;

    assert_eq!(kind(&classify(1, stdout, "")), command());
}

// Daemon effective config unavailable (gcode_errors.py:242-248, runtime_output.py:5).

#[test]
fn an_unreachable_daemon_config_is_config_unavailable() {
    let stderr = "Error: daemon effective config request failed: daemon could not be reached (connection refused)";

    assert_eq!(
        kind(&classify(1, "", stderr)),
        (FailureKind::ConfigUnavailable, false)
    );
}

#[test]
fn a_daemon_config_timeout_is_config_unavailable_with_transient_text() {
    let stderr =
        "Error: Daemon effective config request failed: daemon could not be reached (timeout)";

    assert_eq!(
        kind(&classify(1, "", stderr)),
        (FailureKind::ConfigUnavailable, true)
    );
}

#[test]
fn a_logged_config_warning_does_not_tag_a_later_unrelated_error() {
    // Named difference: Python matched the whole stderr and called this config-unavailable.
    let stderr = "WARN: daemon effective config request failed: daemon could not be reached (timeout)\nError: qdrant upsert rejected the batch";

    assert_eq!(kind(&classify(1, "", stderr)), command());
}

// Transient text on command failures (sync_worker.py:44-47, :85-95).

#[test]
fn missing_embedding_config_is_a_transient_command_failure() {
    let stderr = "Error: Embedding config is required for vector lifecycle commands";

    assert_eq!(kind(&classify(1, "", stderr)), transient_command());
}

#[test]
fn a_hub_handshake_timeout_is_a_transient_command_failure() {
    let one_line = "Error: hub 127.0.0.1:60892 did not answer the startup handshake within 10s";
    let caused_by = "INFO: connecting\nError: failed to open the hub connection\n\nCaused by:\n    0: hub 127.0.0.1:60892 did not answer the startup handshake within 10s";

    assert_eq!(kind(&classify(1, "", one_line)), transient_command());
    assert_eq!(kind(&classify(1, "", caused_by)), transient_command());
}

// Indexed file and project not found (gcode_errors.py:249-265).

#[test]
fn a_missing_indexed_file_names_its_file_and_project() {
    let stderr = "Error: indexed file `src/lib.rs` was not found for project 0b3c1e9a-2f41-4b7a-9c55-6d0e8f1a2b3c";

    assert_eq!(
        classify(1, "", stderr).kind,
        FailureKind::IndexedFileNotFound {
            project_id: "0b3c1e9a-2f41-4b7a-9c55-6d0e8f1a2b3c".to_string(),
            file_path: "src/lib.rs".to_string(),
        }
    );
}

#[test]
fn a_missing_project_is_project_not_found_as_text_or_typed_payload() {
    let text = "Error: Project 'demo' not found";
    let typed = r#"{"error":"project_not_found","message":"Project 'demo' not found"}"#;

    assert_eq!(
        kind(&classify(1, "", text)),
        (FailureKind::ProjectNotFound, false)
    );
    assert_eq!(
        kind(&classify(2, "", typed)),
        (FailureKind::ProjectNotFound, false)
    );
}

// Typed JSON payloads (gcode_errors.py:266-288).

#[test]
fn a_project_no_longer_orphaned_payload_is_a_command_failure() {
    let stderr = r#"{"error":"code_project_no_longer_orphaned","message":"project revived"}"#;

    assert_eq!(kind(&classify(2, "", stderr)), command());
}

#[test]
fn a_typed_timeout_payload_is_a_timeout() {
    let stderr = r#"{"error":"timeout","message":"grant acquisition timed out"}"#;

    assert_eq!(classify(2, "", stderr).kind, FailureKind::Timeout);
}

#[test]
fn a_checkout_payload_is_project_not_found() {
    for code in ["checkout_required", "checkout_mismatch"] {
        let stderr = format!(
            r#"{{"error":"{code}","message":"register the checkout","recovery":"gobby init"}}"#
        );

        assert_eq!(
            kind(&classify(2, "", &stderr)),
            (FailureKind::ProjectNotFound, false),
            "{code}"
        );
    }
}

#[test]
fn a_payload_with_another_code_is_a_command_failure() {
    let stderr = r#"{"error":"path_not_found","message":"path `x` does not exist"}"#;

    assert_eq!(kind(&classify(2, "", stderr)), command());
}

// Transport signatures (gcode_errors.py:39-49, :289-292).

#[test]
fn each_embedding_transport_signature_is_embedding_transport() {
    for stderr in [
        "Error: embedding response was invalid: AI transport failed: error sending request for url (http://localhost:1234/v1/embeddings)",
        "Error: AI Transport Failed: connection reset",
        "Error: Embedding response was invalid: missing data",
    ] {
        assert_eq!(
            classify(1, "", stderr).kind,
            FailureKind::EmbeddingTransport,
            "{stderr}"
        );
    }
}

#[test]
fn each_falkor_transport_signature_is_falkor_transport() {
    for stderr in [
        "Error: graph write failed (os error 35)",
        "Error: graph write failed: Resource temporarily unavailable",
        "Error: graph socket would block",
        "Error: Query timed out",
        "Error: query exceeded Max Execution Time",
    ] {
        assert_eq!(
            classify(1, "", stderr).kind,
            FailureKind::FalkorTransport,
            "{stderr}"
        );
    }
}

#[test]
fn embedding_signatures_win_over_falkor_signatures() {
    let stderr = "Error: AI transport failed: query timed out";

    assert_eq!(
        classify(1, "", stderr).kind,
        FailureKind::EmbeddingTransport
    );
}

// Anything else (gcode_errors.py:293).

#[test]
fn any_other_failure_is_a_command_failure_with_its_exit_and_error_block() {
    let failure = classify(
        1,
        "",
        "WARN: slow\nError: boom\n\nCaused by:\n    disk full",
    );
    let silent = classify(7, "", "");

    assert_eq!(kind(&failure), command());
    assert_eq!(
        failure.detail,
        "gcode exited 1: Error: boom\n\nCaused by:\n    disk full"
    );
    assert_eq!(silent.detail, "gcode exited 7: <no stderr>");
}

// Zero exits (sync_worker.py:756-766 and :780-781, :806-807; both stores call _run_json,
// gcode_gateway.py:562-578 from :216 and :378).

#[test]
fn a_clean_or_skipped_zero_exit_succeeds_and_non_json_output_fails() {
    for stdout in [
        r#"{"success":true,"status":"ok","synced_files":1}"#,
        r#"{"success":true,"status":"skipped","reason":"source_missing"}"#,
    ] {
        assert_eq!(check_success("vector", stdout), Ok(()), "{stdout}");
    }
    for stdout in ["synced", ""] {
        let failure = check_success("vector", stdout).expect_err(stdout);

        assert_eq!(kind(&failure), command(), "{stdout:?}");
    }
}

#[test]
fn a_degraded_zero_exit_is_a_command_failure_naming_its_detail() {
    let cases = [
        (
            r#"{"success":false}"#,
            "gcode graph sync-file incomplete: degraded projection",
        ),
        (
            r#"{"status":"degraded"}"#,
            "gcode graph sync-file incomplete: degraded",
        ),
        (
            r#"{"status":"failed"}"#,
            "gcode graph sync-file incomplete: failed",
        ),
        (
            r#"{"status":"error"}"#,
            "gcode graph sync-file incomplete: error",
        ),
        (
            r#"{"status":"busy"}"#,
            "gcode graph sync-file incomplete: busy",
        ),
        (
            r#"{"status":"ok","degraded":true}"#,
            "gcode graph sync-file incomplete: ok",
        ),
        (
            r#"{"status":"ok","error":"qdrant down"}"#,
            "gcode graph sync-file incomplete: qdrant down",
        ),
    ];
    for (stdout, detail) in cases {
        let failure = check_success("graph", stdout).expect_err(stdout);

        assert_eq!(kind(&failure), command(), "{stdout}");
        assert_eq!(failure.detail, detail, "{stdout}");
    }
}

#[test]
fn a_json_value_that_is_not_an_object_is_a_command_failure() {
    let failure = check_success("vector", "[1, 2]").expect_err("array result");

    assert_eq!(kind(&failure), command());
}

// Redaction (security owed item: no credential reaches detail or a store error).

#[test]
fn redact_strips_url_userinfo_and_query_and_credential_values() {
    let text =
        format!("connect {SECRET_URL} failed; password=hunter2 API_KEY=sk-live-77 port=5432");

    let redacted = redact(&text);

    assert_no_secret(&redacted);
    assert!(redacted.contains("127.0.0.1:1/gobby"), "{redacted}");
    assert!(redacted.contains("port=5432"), "{redacted}");
}

#[test]
fn redact_strips_token_secret_and_bearer_values() {
    let text =
        "token=fixture-token-a secret=fixture-secret-b Authorization: Bearer fixture-bearer-c done";

    let redacted = redact(text);

    for secret in ["fixture-token-a", "fixture-secret-b", "fixture-bearer-c"] {
        assert!(
            !redacted.contains(secret),
            "{secret} leaked into {redacted:?}"
        );
    }
    assert!(redacted.ends_with(" done"), "{redacted}");
}

#[test]
fn redact_handles_a_multi_byte_char_before_a_key() {
    assert_eq!(redact("é=1"), "é=1");

    let redacted = redact("ütoken=fixture-token-d done");

    assert!(!redacted.contains("fixture-token-d"), "{redacted}");
    assert!(redacted.ends_with(" done"), "{redacted}");
}

#[test]
fn redact_keeps_text_without_credentials() {
    let text = "Error: indexed file `src/a.rs` was not found for project p (os error 35)";

    assert_eq!(redact(text), text);
}

#[test]
fn a_classified_failure_detail_is_redacted() {
    let stderr = format!("Error: graph connect to {SECRET_URL} would block");

    let failure = classify(1, "", &stderr);

    assert_eq!(failure.kind, FailureKind::FalkorTransport);
    assert_no_secret(&failure.detail);
}

#[test]
fn a_degraded_result_detail_is_redacted() {
    let stdout = format!(r#"{{"status":"degraded","error":"qdrant at {SECRET_URL} refused"}}"#);

    let failure = check_success("vector", &stdout).expect_err("degraded");

    assert!(failure.detail.contains("qdrant at"));
    assert_no_secret(&failure.detail);
}

#[test]
fn an_unreachable_hub_is_pool_unavailable_without_its_credentials() {
    let store = HubSyncStore::new(SyncHub::new(SECRET_URL, MACHINE), None);

    let error = store.list_projects().expect_err("hub is unreachable");

    match error {
        StoreError::PoolUnavailable(detail) => assert_no_secret(&detail),
        StoreError::Other(detail) => panic!("expected pool unavailable, got {detail:?}"),
    }
}

// Root expansion (sync_worker.py:395-398).

#[test]
fn expand_root_replaces_only_a_leading_tilde_component() {
    let home = Path::new("/home/me");

    assert_eq!(expand_root("~", Some(home)), PathBuf::from("/home/me"));
    assert_eq!(
        expand_root("~/src/x", Some(home)),
        PathBuf::from("/home/me/src/x")
    );
    assert_eq!(
        expand_root("/abs/~/x", Some(home)),
        PathBuf::from("/abs/~/x")
    );
    assert_eq!(expand_root("~x/src", Some(home)), PathBuf::from("~x/src"));
    assert_eq!(
        expand_root("rel/../x", Some(home)),
        PathBuf::from("rel/../x")
    );
    assert_eq!(expand_root("~/src", None), PathBuf::from("~/src"));
}

// The child run.

// These fixtures execute a chmod'd POSIX shell script as gcode.
#[cfg(unix)]
fn fake_gcode(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("gcode");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake gcode");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake gcode");
    path
}

#[cfg(unix)]
fn overlay(dir: &Path) -> ProviderEnvironment {
    ProviderEnvironment::from([
        (
            OsString::from("SYNC_HUB_RECORD"),
            dir.join("record").into_os_string(),
        ),
        (OsString::from("SYNC_HUB_MARKER"), OsString::from("granted")),
    ])
}

#[cfg(unix)]
const RECORDING_OK: &str = r#"printf '%s\n' "$@" > "$SYNC_HUB_RECORD"
printf 'marker=%s\n' "$SYNC_HUB_MARKER" >> "$SYNC_HUB_RECORD"
echo '{"success":true,"status":"ok"}'"#;

#[cfg(unix)]
fn record(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("record"))
        .expect("fake gcode record")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn installed_projector_runs_the_managed_gcode() {
    let projector = GcodeCliProjector::installed(ProviderEnvironment::new()).expect("a home");

    assert_eq!(
        projector.binary(),
        native_bin_dir()
            .expect("a home")
            .join(native_bin_name("gcode"))
    );
}

#[cfg(unix)]
#[test]
fn vector_sync_runs_python_argv_with_the_overlay_environment() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), RECORDING_OK), overlay(dir.path()));

    let outcome = projector.sync_vector(root.path(), "src/a.rs", Duration::from_secs(10));

    assert_eq!(outcome, Ok(()));
    let root = root.path().to_string_lossy().into_owned();
    assert_eq!(
        record(dir.path()),
        [
            "vector",
            "sync-file",
            "--file=src/a.rs",
            "--project",
            root.as_str(),
            "--allow-missing-indexed-file",
            "--format",
            "json",
            "marker=granted",
        ]
    );
}

#[cfg(unix)]
#[test]
fn graph_sync_runs_python_argv() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), RECORDING_OK), overlay(dir.path()));

    let outcome = projector.sync_graph(root.path(), "-dash.rs", Duration::from_secs(10));

    assert_eq!(outcome, Ok(()));
    let root = root.path().to_string_lossy().into_owned();
    assert_eq!(
        record(dir.path())[..8],
        [
            "graph",
            "sync-file",
            "--file=-dash.rs",
            "--project",
            root.as_str(),
            "--allow-missing-indexed-file",
            "--format",
            "json",
        ]
    );
}

/// gcode_errors.py:202-209 (`_validate_user_gcode_value`, gateway :203, :365): an absolute
/// path or a `..` segment is refused before any child runs. Python raises a gateway error that
/// neither store retries, so the kind is a non-transient `Command`.
#[test]
fn an_absolute_or_parent_escaping_file_path_is_refused_before_any_child_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    #[cfg(unix)]
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), RECORDING_OK), overlay(dir.path()));
    #[cfg(not(unix))]
    let projector =
        GcodeCliProjector::new(dir.path().join("absent-gcode"), ProviderEnvironment::new());

    for file_path in [
        "/etc/passwd",
        r"C:\x",
        r"\\host\share\x",
        "../x",
        "a/../../x",
        "a/../b",
        r"a\..\b",
    ] {
        for (store, outcome) in [
            (
                "vector",
                projector.sync_vector(root.path(), file_path, Duration::from_secs(10)),
            ),
            (
                "graph",
                projector.sync_graph(root.path(), file_path, Duration::from_secs(10)),
            ),
        ] {
            let failure = outcome.expect_err(file_path);

            assert_eq!(kind(&failure), command(), "{store} {file_path}");
            #[cfg(unix)]
            assert!(
                !dir.path().join("record").exists(),
                "{store} {file_path} ran the child"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_failed_child_is_classified_from_its_exit_stdout_and_stderr() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let busy = r#"echo '{"completed_files":[],"busy_files":["src/a.rs"]}'
echo 'WARN: lock held' >&2
exit 3"#;
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), busy), ProviderEnvironment::new());

    let failure = projector
        .sync_vector(root.path(), "src/a.rs", Duration::from_secs(10))
        .expect_err("busy child");

    assert_eq!(failure.kind, FailureKind::Busy);
}

#[cfg(unix)]
#[test]
fn a_failed_childs_credentials_stay_out_of_the_detail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let body = format!("echo 'Error: cannot reach {SECRET_URL}' >&2\nexit 1");
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), &body), ProviderEnvironment::new());

    let failure = projector
        .sync_graph(root.path(), "src/a.rs", Duration::from_secs(10))
        .expect_err("failing child");

    assert_eq!(failure.kind, FailureKind::Command);
    assert_no_secret(&failure.detail);
}

#[cfg(unix)]
#[test]
fn a_degraded_zero_exit_child_is_a_command_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let body = r#"echo '{"success":true,"status":"degraded"}'"#;
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), body), ProviderEnvironment::new());

    let failure = projector
        .sync_vector(root.path(), "src/a.rs", Duration::from_secs(10))
        .expect_err("degraded child");

    assert_eq!(failure.kind, FailureKind::Command);
    assert_eq!(
        failure.detail,
        "gcode vector sync-file incomplete: degraded"
    );
}

#[cfg(unix)]
// test-quality: allow NO_ASSERTION -- stop_child checks child exit and that the released child cannot persist a write.
#[test]
fn stopped_sync_reaps_its_child_before_returning() {
    stop_child(false, End::Stop);
}

#[cfg(unix)]
// test-quality: allow NO_ASSERTION -- stop_child checks child exit and that the released child cannot persist a write.
#[test]
fn stopped_maintenance_reaps_its_child_before_returning() {
    stop_child(true, End::Stop);
}

#[cfg(unix)]
// test-quality: allow NO_ASSERTION -- stop_child checks child exit and that the released child cannot persist a write.
#[test]
fn dropping_the_driver_future_cancels_the_sync_child() {
    stop_child(false, End::Drop);
}

#[cfg(unix)]
// test-quality: allow NO_ASSERTION -- stop_child checks child exit and that the released child cannot persist a write.
#[test]
fn a_maintenance_child_cannot_write_after_the_pass_deadline_and_stop() {
    stop_child(true, End::Deadline);
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq)]
enum End {
    Stop,
    Drop,
    Deadline,
}

#[cfg(unix)]
fn stop_child(maintenance: bool, end: End) {
    use gobby_codeindex::jobs::maintenance::{GcodeCliReindexer, Reindexer};
    use gobby_codeindex::jobs::{JobOutcome, JobSlot, JobSpec, run_blocking};
    use gobby_core::periodic::NativeStop;

    let dir = tempfile::tempdir().expect("isolated child");
    let root = dir.path().to_owned();
    let started = root.join("started");
    let release = root.join("release");
    let committed = root.join("committed");
    let binary = fake_gcode(
        &root,
        r#"cd "$(dirname "$0")" || exit 1
touch started
while [ ! -e release ]; do sleep 0.02; done
touch committed
echo '{}'"#,
    );
    let spec = JobSpec {
        name: "code-index-stop-test",
        timeout_key: "code_index.test_timeout_seconds",
    };
    let slot = JobSlot::default();
    let (stopper, stop) = tokio::sync::watch::channel(false);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("test runtime");
    let deadline = if end == End::Deadline {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(30)
    };
    let run = run_blocking(&spec, &slot, deadline, NativeStop(stop), move |_| {
        let timeout = Duration::from_secs(20);
        let env = ProviderEnvironment::new();
        if maintenance {
            GcodeCliReindexer::new(binary).reindex(&root, &env, timeout);
        } else {
            let _ = GcodeCliProjector::new(binary, env).sync_graph(&root, "src/a.rs", timeout);
        }
        Ok(())
    });
    let outcome = rt.block_on(async {
        tokio::pin!(run);
        let until = Instant::now() + Duration::from_secs(5);
        while !started.exists() {
            assert!(Instant::now() < until, "child did not start");
            tokio::select! {
                result = &mut run => panic!("child returned before the stop: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        match end {
            End::Stop => {
                stopper.send(true).expect("stop the step");
                Some(tokio::time::timeout(Duration::from_secs(5), run).await)
            }
            End::Drop => None,
            End::Deadline => Some(tokio::time::timeout(Duration::from_secs(5), run).await),
        }
    });
    if end == End::Deadline {
        // The driver has already returned. A later daemon stop cannot rely on a
        // receiver still being polled to protect the job's remaining work.
        let _ = stopper.send(true);
    }
    let returned_early = slot.is_busy();
    if end != End::Stop {
        let until = Instant::now() + Duration::from_secs(5);
        while slot.is_busy() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    std::fs::write(release, "").expect("release a surviving child");
    let until = Instant::now() + Duration::from_secs(5);
    while slot.is_busy() {
        assert!(Instant::now() < until, "worker did not settle");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !committed.exists(),
        "child wrote after stop, maintenance={maintenance}"
    );
    if end == End::Stop {
        assert!(!returned_early, "step returned before the child was reaped");
    }
    if let Some(outcome) = outcome {
        let expected = if end == End::Deadline {
            JobOutcome::DeadlineExceeded(deadline)
        } else {
            JobOutcome::Stopped
        };
        assert_eq!(outcome.expect("step exceeded its stop budget"), expected);
    }
}

#[cfg(unix)]
#[test]
fn a_child_past_its_timeout_is_stopped_as_a_timeout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let projector = GcodeCliProjector::new(
        fake_gcode(dir.path(), "echo 'Error: still working' >&2\nexec sleep 30"),
        ProviderEnvironment::new(),
    );
    let started = Instant::now();

    let failure = projector
        .sync_graph(root.path(), "src/a.rs", Duration::from_millis(300))
        .expect_err("timed out child");

    assert_eq!(failure.kind, FailureKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn a_timed_out_childs_tree_is_stopped_with_a_grandchild_holding_its_output() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let projector = GcodeCliProjector::new(
        fake_gcode(dir.path(), "sleep 30 &\nwait"),
        ProviderEnvironment::new(),
    );
    let started = Instant::now();

    let failure = projector
        .sync_vector(root.path(), "src/a.rs", Duration::from_millis(300))
        .expect_err("timed out tree");

    assert_eq!(failure.kind, FailureKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_dotted_file_name_is_not_a_parent_segment() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    #[cfg(unix)]
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), RECORDING_OK), overlay(dir.path()));
    #[cfg(not(unix))]
    let projector =
        GcodeCliProjector::new(dir.path().join("absent-gcode"), ProviderEnvironment::new());

    let outcome = projector.sync_vector(root.path(), "a..b.rs", Duration::from_secs(10));

    #[cfg(unix)]
    {
        assert_eq!(outcome, Ok(()));
        assert_eq!(record(dir.path())[2], "--file=a..b.rs");
    }
    #[cfg(not(unix))]
    assert_eq!(
        outcome.expect_err("absent gcode").kind,
        FailureKind::Unavailable
    );
}

#[cfg(unix)]
#[test]
fn a_zero_exit_past_the_stdout_cap_is_a_command_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let body = format!("head -c {} /dev/zero | tr '\\0' 'x'", STDOUT_CAP + 1);
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), &body), ProviderEnvironment::new());

    let failure = projector
        .sync_vector(root.path(), "src/a.rs", Duration::from_secs(10))
        .expect_err("overflowed stdout");

    assert_eq!(kind(&failure), command());
    assert!(failure.detail.len() < 200, "{}", failure.detail);
}

#[cfg(unix)]
#[test]
fn a_failed_childs_stderr_is_kept_only_to_its_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let body = format!(
        "echo 'Error: long' >&2\nhead -c {} /dev/zero | tr '\\0' 'y' >&2\nexit 1",
        STDERR_CAP * 4
    );
    let projector =
        GcodeCliProjector::new(fake_gcode(dir.path(), &body), ProviderEnvironment::new());

    let failure = projector
        .sync_graph(root.path(), "src/a.rs", Duration::from_secs(10))
        .expect_err("failing child");

    assert_eq!(failure.kind, FailureKind::Command);
    assert!(
        failure.detail.len() <= STDERR_CAP + 64,
        "{}",
        failure.detail.len()
    );
}

/// Python's `returncode` is negative for a signal death; the classification keeps it.
#[cfg(unix)]
#[test]
fn a_signal_killed_child_is_classified_with_its_negative_signal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let projector = GcodeCliProjector::new(
        fake_gcode(dir.path(), "echo 'Error: stopping' >&2\nkill -TERM $$"),
        ProviderEnvironment::new(),
    );

    let failure = projector
        .sync_graph(root.path(), "src/a.rs", Duration::from_secs(10))
        .expect_err("signalled child");

    assert_eq!(failure.kind, FailureKind::Command);
    assert_eq!(failure.detail, "gcode exited -15: Error: stopping");
}

#[test]
fn a_missing_binary_is_unavailable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = tempfile::tempdir().expect("root");
    let projector =
        GcodeCliProjector::new(dir.path().join("absent-gcode"), ProviderEnvironment::new());

    let failure = projector
        .sync_vector(root.path(), "src/a.rs", Duration::from_secs(10))
        .expect_err("no binary");

    assert_eq!(failure.kind, FailureKind::Unavailable);
}

// Carried review nits (pair 4).

#[test]
fn redact_strips_a_userinfo_password_holding_a_slash() {
    let redacted = redact("connect postgresql://gobby:hun/ter2@h/db done");

    assert!(!redacted.contains("hun/ter2"), "{redacted}");
    assert!(!redacted.contains("ter2"), "{redacted}");
    assert!(redacted.contains("h/db done"), "{redacted}");
}

/// A Rust-only bound: Python never caps this detail, but it is logged and stored per file.
#[test]
fn a_degraded_results_error_detail_is_capped() {
    let stdout = serde_json::json!({"status": "ok", "error": "e".repeat(10_000)}).to_string();

    let failure = check_success("vector", &stdout).expect_err("degraded result");

    assert_eq!(kind(&failure), command());
    assert!(failure.detail.len() < 1200, "{}", failure.detail.len());
    assert!(
        failure.detail.ends_with("[truncated]"),
        "{}",
        failure.detail
    );
}

/// Python renders a non-string `error` with `str()`.
#[test]
fn a_non_string_error_detail_reads_as_python_renders_it() {
    let cases = [
        (r#"{"error":true}"#, "True"),
        (r#"{"error":{"k":"v"}}"#, "{'k': 'v'}"),
        (r#"{"error":[1,"a"]}"#, "[1, 'a']"),
    ];
    for (stdout, shown) in cases {
        let failure = check_success("graph", stdout).expect_err(stdout);

        assert_eq!(
            failure.detail,
            format!("gcode graph sync-file incomplete: {shown}"),
            "{stdout}"
        );
    }
}

/// `Path("~/").expanduser()` is the home itself, and `~user` names that user's home. An
/// unknown user is kept as written, where Python 3.13 raises and aborts the pass: a named
/// difference, so eligibility classifies the root instead.
#[test]
fn expand_root_follows_python_expanduser_for_a_bare_home_and_a_named_user() {
    let home = Path::new("/home/me");
    let root_home = if cfg!(not(unix)) {
        "~root/etc"
    } else if cfg!(target_os = "macos") {
        "/var/root/etc"
    } else {
        "/root/etc"
    };

    assert_eq!(expand_root("~/", Some(home)).as_os_str(), home.as_os_str());
    assert_eq!(
        expand_root("~root/etc", Some(home)),
        PathBuf::from(root_home)
    );
    assert_eq!(
        expand_root("~nosuchuser-4957/x", Some(home)),
        PathBuf::from("~nosuchuser-4957/x")
    );
}
