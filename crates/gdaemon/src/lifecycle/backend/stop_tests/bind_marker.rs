//! A Rust-mode start clears the active marker it found before its spawn once its listener is
//! bound, as Python's own listen does. A marker that changed during the start, or a start that
//! never binds, keeps it. The persistent source record is never cleared.
//!
//! The fixture parks `http_serve` until the test releases it, so "before the bind" is a point
//! the test holds, not a moment it races.

use super::*;

const SERVE: &str = "services.start.http_serve";

/// A marker as a CLI writes it, `age` seconds old. A full restart's marker is fresh; a stale
/// one is ignored by every reader, so writing it mid-start does not stop the generation.
fn marker(intent: &str, age: f64) -> Vec<u8> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs_f64();
    serde_json::to_vec(&json!({ "source": "cli", "intent": intent, "timestamp": now - age }))
        .expect("the marker serializes")
}

/// The marker files at the parked bind and once generation 1 is attached.
struct Sampled {
    at_bind: [Option<Vec<u8>>; 2],
    attached: [Option<Vec<u8>>; 2],
}

/// Runs generation 1 with `http_serve` parked. `before_spawn` is written to both marker files
/// before the lifetime starts, and `during_start` to the active marker while the bind is
/// parked. `extra` adds fixture script keys.
async fn sample(
    before_spawn: Option<&[u8]>,
    during_start: Option<&[u8]>,
    extra: &[(&str, Value)],
) -> Sampled {
    let home = tempfile::tempdir().expect("a temporary home");
    let path = home.path();
    if let Some(bytes) = before_spawn {
        for name in [ACTIVE, SOURCE] {
            std::fs::write(path.join(name), bytes).expect("write the marker before the spawn");
        }
    }
    let mut script = json!({ "periodic_groups": [FREE_A, FREE_B], SERVE: { "park": true } });
    for (key, value) in extra {
        script[*key] = value.clone();
    }
    let mut supervisor = stop_supervisor(path, &script);
    let ops = supervisor.worker_ops();
    let life = Lifetime::new();
    let (exit, sampled) = life
        .run(&mut supervisor, async {
            assert!(
                life.wait(SPAWN_WAIT, || path.join("op-parked").exists())
                    .await,
                "the bind is parked"
            );
            if let Some(bytes) = during_start {
                std::fs::write(path.join(ACTIVE), bytes).expect("write the marker mid-start");
            }
            let at_bind = marker_files(path);
            std::fs::write(path.join("op-release"), b"").expect("release the bind");
            assert!(attached(&ops, path).await, "generation 1 attached");
            Sampled {
                at_bind,
                attached: marker_files(path),
            }
        })
        .await;
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    sampled
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_marker_from_before_the_spawn_stays_until_the_bind_and_is_cleared_after_it() {
    let restart = marker("restart", 0.0);
    let sampled = sample(Some(&restart), None, &[]).await;
    assert_eq!(
        sampled.at_bind,
        [Some(restart.clone()), Some(restart.clone())],
        "the marker stays until the listener is bound"
    );
    assert_eq!(
        sampled.attached,
        [None, Some(restart)],
        "the bind cleared the active marker and kept the source record"
    );
}

/// A start entry after the bind fails: the listener is still bound, so the marker is cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_entry_after_the_bind_still_clears_the_marker() {
    let restart = marker("restart", 0.0);
    let failed = json!({ "op_failed": "after the bind" });
    let sampled = sample(
        Some(&restart),
        None,
        &[("services.start.web_chat_runtime", failed)],
    )
    .await;
    assert_eq!(sampled.attached, [None, Some(restart)]);
}

/// A marker that changed during the start belongs to whoever wrote it, and stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_marker_written_during_the_start_is_kept() {
    let restart = marker("restart", 0.0);
    let later = marker("stop", 300.0);
    let sampled = sample(Some(&restart), Some(&later), &[]).await;
    assert_eq!(sampled.attached, [Some(later), Some(restart)]);
}

/// With no marker before the spawn, a marker written during the start stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_with_no_marker_before_it_keeps_a_later_one() {
    let later = marker("stop", 300.0);
    let sampled = sample(None, Some(&later), &[]).await;
    assert_eq!(sampled.attached, [Some(later), None]);
}

/// A start whose bind fails never cleared anything: the marker is there in the crash backoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_never_binds_keeps_the_marker() {
    let home = tempfile::tempdir().expect("a temporary home");
    let path = home.path();
    let restart = marker("restart", 0.0);
    for name in [ACTIVE, SOURCE] {
        std::fs::write(path.join(name), &restart).expect("write the marker before the spawn");
    }
    let script = json!({
        "periodic_groups": [FREE_A, FREE_B],
        SERVE: { "op_failed": "no listener" },
    });
    let mut supervisor = stop_supervisor(path, &script);
    let mut status = supervisor.subscribe();
    let life = Lifetime::new();
    let (exit, (crashed, files)) = life
        .run(&mut supervisor, async {
            let crashed = backoff_entered(&mut status).await;
            (crashed, marker_files(path))
        })
        .await;
    assert!(crashed, "the failed bind took the crash backoff");
    assert!(exit.is_ok(), "the lifetime ends cleanly: {exit:?}");
    assert_eq!(files, [Some(restart.clone()), Some(restart)]);
}
