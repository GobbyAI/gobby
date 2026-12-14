use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use super::{GenerationError, droid_auth_hint, unless_cancelled};

/// Python `_DROID_AUTH_ERROR_HINT` (_text_generation_adapters.py:71-74).
const HINT: &str = "Droid ran in an isolated temporary home; set FACTORY_API_KEY for headless auth \
                    without reusing your real Droid session state.";

#[test]
fn unauthorized_message_without_factory_key_gains_hint() {
    assert_eq!(
        droid_auth_hint("Error: 401 Unauthorized".into(), None),
        format!("Error: 401 Unauthorized {HINT}")
    );
}

#[test]
fn hyphenated_log_in_message_gains_hint() {
    assert_eq!(
        droid_auth_hint("Please log-in again".into(), None),
        format!("Please log-in again {HINT}")
    );
}

#[test]
fn empty_factory_key_counts_as_absent() {
    assert_eq!(
        droid_auth_hint("Error: 401 Unauthorized".into(), Some(OsStr::new(""))),
        format!("Error: 401 Unauthorized {HINT}")
    );
}

#[test]
fn present_factory_key_suppresses_hint_born_passing() {
    assert_eq!(
        droid_auth_hint(
            "Error: 401 Unauthorized".into(),
            Some(OsStr::new("synthetic-factory-key"))
        ),
        "Error: 401 Unauthorized"
    );
}

#[test]
fn message_without_auth_marker_is_unchanged_born_passing() {
    assert_eq!(
        droid_auth_hint("Synthetic droid refusal.".into(), None),
        "Synthetic droid refusal."
    );
}

/// Blocking work held on a gate the test releases, owning a directory as the generation
/// workspace task owns its `TempDir`.
fn held_workspace() -> (
    PathBuf,
    mpsc::Sender<()>,
    JoinHandle<()>,
    oneshot::Receiver<()>,
) {
    let dir = tempfile::tempdir().expect("synthetic workspace");
    let path = dir.path().to_owned();
    let (gate, held) = mpsc::channel::<()>();
    let (done, removed) = oneshot::channel();
    let work = tokio::task::spawn_blocking(move || {
        let _ = held.recv();
        drop(dir);
        let _ = done.send(());
    });
    (path, gate, work, removed)
}

#[tokio::test]
async fn cancel_ends_held_blocking_work_and_detaches_it() {
    let (path, gate, work, removed) = held_workspace();
    let (cancel, signal) = watch::channel(false);
    cancel.send_replace(true);
    let result = tokio::time::timeout(Duration::from_secs(2), unless_cancelled(work, signal)).await;
    assert!(
        matches!(
            &result,
            Ok(Err(GenerationError::Failed(message))) if message == "Text generation cancelled"
        ),
        "held blocking work ends at the cancel: {result:?}"
    );
    assert!(path.exists(), "the detached work still owns its workspace");
    drop(gate);
    tokio::time::timeout(Duration::from_secs(5), removed)
        .await
        .expect("detached workspace cleanup timed out")
        .expect("detached workspace cleanup dropped its completion signal");
    assert!(
        !path.exists(),
        "the detached work removes its workspace when it finishes"
    );
}

#[tokio::test]
async fn cancel_arriving_during_workspace_removal_detaches_cleanup() {
    let (path, gate, removal, removed) = held_workspace();
    let (cancel, signal) = watch::channel(false);
    let waiting = unless_cancelled(removal, signal);
    tokio::pin!(waiting);
    // Poll the waiter with cancellation still clear and the removal still held.
    tokio::select! {
        biased;
        result = &mut waiting => panic!("held workspace removal finished early: {result:?}"),
        () = std::future::ready(()) => {}
    }

    cancel.send_replace(true);
    let result = tokio::time::timeout(Duration::from_secs(2), waiting).await;
    assert!(
        matches!(
            &result,
            Ok(Err(GenerationError::Failed(message))) if message == "Text generation cancelled"
        ),
        "late cancellation stops waiting for cleanup: {result:?}"
    );
    assert!(path.exists(), "detached cleanup retains the held workspace");

    drop(gate);
    tokio::time::timeout(Duration::from_secs(5), removed)
        .await
        .expect("detached workspace cleanup timed out")
        .expect("detached workspace cleanup dropped its completion signal");
    assert!(!path.exists(), "released cleanup removes the workspace");
}

#[tokio::test]
async fn uncancelled_work_returns_its_output_born_passing() {
    let (_cancel, signal) = watch::channel(false);
    let result = unless_cancelled(async { 7 }, signal).await;
    assert!(
        matches!(result, Ok(7)),
        "work finishing first returns its output"
    );
}
