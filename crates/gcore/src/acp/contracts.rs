use std::ffi::OsStr;
use std::io;
use std::time::Duration;

use serde_json::{Value, json};

use super::diagnostics::initialize_diagnostic;
use super::filesystem::{commit_atomic_write, resolve_contained as resolve_without_roots};
use super::protocol::{cancel_preserving_interruption, prompt_idle_timeout};
use super::transport::{SHUTDOWN_STEPS, ShutdownStep, next_shutdown_step, write_rpc_result};

#[test]
fn acp_stop_uses_eof_terminate_kill_ladder() {
    use ShutdownStep::{CloseStdin, Kill, Terminate, Wait};
    let grace = Duration::from_secs(15);
    let full = [
        CloseStdin,
        Wait(Some(grace)),
        Terminate,
        Wait(Some(grace)),
        Kill,
        Wait(None),
    ];
    // The process exits during the first wait, the second, or the final reap.
    for expected in [&full[..2], &full[..4], &full[..]] {
        let mut steps = SHUTDOWN_STEPS.into_iter();
        let mut observed = Vec::new();
        while let Some(step) = next_shutdown_step(&mut steps, observed.len() == expected.len()) {
            observed.push(step);
        }
        assert_eq!(observed, expected);
    }
}

#[tokio::test]
async fn prompt_cancellation_preserves_cancellation_when_cancel_write_fails() {
    let mut attempted = false;
    let result = cancel_preserving_interruption(
        io::Error::new(io::ErrorKind::Interrupted, "synthetic caller cancellation"),
        async || {
            attempted = true;
            Err(io::ErrorKind::BrokenPipe.into())
        },
    )
    .await;
    assert!(attempted);
    assert_eq!(result.kind(), io::ErrorKind::Interrupted);
    assert_eq!(result.to_string(), "synthetic caller cancellation");
}

#[tokio::test]
async fn write_json_rpc_result_ignores_closed_client_pipe() {
    let (mut writer, reader) = tokio::io::duplex(64);
    drop(reader);
    let response = write_rpc_result(&mut writer, &json!(2), &Value::Null).await;
    assert!(
        response.is_ok(),
        "a closed input pipe cannot turn a provider request into a client error: {response:?}"
    );
}

#[test]
fn write_text_file_preserves_write_error_when_cleanup_fails() {
    let mut cleaned = false;
    let error = commit_atomic_write(
        || {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "replace failed",
            ))
        },
        || {
            cleaned = true;
            Err(io::Error::other("staging cleanup failed"))
        },
    )
    .expect_err("retain the failed replace");
    assert!(cleaned);
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(error.to_string(), "replace failed");
}

#[test]
fn acp_prompt_timeout_uses_explicit_positive_finite_override_then_env_then_default() {
    for (explicit, env, expected) in [
        (Some(12.5), Some("18"), 12.5),
        (None, Some("18"), 18.0),
        (Some(0.0), Some("18"), 18.0),
        (Some(f64::NAN), Some("18"), 18.0),
        (Some(f64::INFINITY), Some("18"), 18.0),
        (None, Some("-1"), 120.0),
        (None, Some("NaN"), 120.0),
        (None, Some("inf"), 120.0),
        (None, Some("malformed"), 120.0),
        (None, None, 120.0),
    ] {
        assert_eq!(
            prompt_idle_timeout(explicit, env.map(OsStr::new)),
            Duration::from_secs_f64(expected)
        );
    }
}

#[test]
fn filesystem_requires_a_usable_root_or_session_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().canonicalize().unwrap().join("fixture");
    assert_eq!(
        resolve_without_roots(&target, &[], None),
        Err((-32000, "No ACP session roots are available")),
    );
}

#[test]
fn acp_initialize_diagnostics_keep_provider_context_without_secrets() {
    let synthetic = "synthetic-init-value";
    assert_eq!(
        initialize_diagnostic(
            "grok",
            "Grok",
            "contract-test",
            &json!({"protocolVersion":1,"trace":format!("detail {synthetic}")}),
            &[synthetic],
        ),
        json!({
            "provider":"grok",
            "provider_display":"Grok",
            "purpose":"contract-test",
            "payload":{"protocolVersion":1,"trace":"detail [REDACTED]"},
        }),
    );
}
