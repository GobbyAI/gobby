use std::process::Command;
use std::sync::atomic::Ordering;

use super::*;
use crate::hosts::StopOutcome;
use crate::turn_output::TurnStreamError;

const MARKER_PATH: &str = "GOBBY_CODEX_TEST_DORMANCY_MARKER";

#[tokio::test]
async fn default_registry_and_empty_executable_refuse_without_launching_codex() {
    let Some(marker_path) = std::env::var_os(MARKER_PATH) else {
        let fixture = Fixture::new(":", None);
        let fake_codex = fixture.root.join("codex");
        fs::copy(fixture.root.join("codex-fixture"), fake_codex).unwrap();
        let path = std::env::join_paths([
            fixture.root.as_path(),
            std::path::Path::new("/usr/bin"),
            std::path::Path::new("/bin"),
        ])
        .unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!(
            "{module}::default_registry_and_empty_executable_refuse_without_launching_codex"
        );
        let child = Command::new(std::env::current_exe().unwrap())
            .env("PATH", path)
            .env(MARKER_PATH, fixture.root.join("codex.wire"))
            .args(["--exact", &test, "--nocapture"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    };

    let marker_path = PathBuf::from(marker_path);
    for use_default_registry in [true, false] {
        let mut fixture = Fixture::new(":", Some("thread-a"));
        let ports = fixture.output.ports.clone();
        let hosts = if use_default_registry {
            ChatHosts::new(ports.clone())
        } else {
            ChatHosts::with_providers(
                ports.clone(),
                HashMap::from([("codex", Arc::new(Host::default()) as Arc<dyn ProviderHost>)]),
            )
        };
        fixture.runtime = ChatRuntime::default()
            .with_turn_host(Arc::new(hosts))
            .with_lifecycle(ports);
        finished(fixture.turn()).await;
        assert!(!marker_path.exists(), "the PATH fixture was started");
        let frames = fixture.output.frames.lock().unwrap();
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame["type"] == "error")
                .count(),
            1
        );
        assert_eq!(*fixture.output.ports.acknowledgements.lock().unwrap(), 0);
    }
}

fn process_markers(wire: &str) -> Vec<&str> {
    wire.lines()
        .filter(|line| matches!(*line, "start" | "stop"))
        .collect()
}

#[tokio::test]
async fn failed_stop_keeps_the_same_connection_available_for_retry() {
    let fixture = Fixture::new(COMPLETED, None);
    finished(fixture.turn()).await;
    let target = target();
    let session = fixture.provider.session(&target).unwrap();
    let connection = session.state.lock().await.connection.clone();
    connection.refuse_next_stop.store(true, Ordering::Release);

    assert!(fixture.provider.stop(&target).await.is_err());
    assert_eq!(process_markers(&fixture.wire()), ["start"]);
    assert!(matches!(
        fixture.provider.stop(&target).await,
        Ok(StopOutcome::Stopped)
    ));
    assert_eq!(process_markers(&fixture.wire()), ["start", "stop"]);
}

#[tokio::test]
async fn ready_waits_for_stop_before_connecting_a_replacement() {
    let fixture = Fixture::new(COMPLETED, None);
    finished(fixture.turn()).await;
    let target = target();
    let session = fixture.provider.session(&target).unwrap();
    let connection = session.state.lock().await.connection.clone();
    connection.retired.store(true, Ordering::Release);
    connection.refuse_next_stop.store(true, Ordering::Release);

    assert!(matches!(
        fixture.provider.ready(&target, &session).await,
        Err(TurnStreamError::Connection)
    ));
    assert!(Arc::ptr_eq(
        &session.state.lock().await.connection,
        &connection
    ));
    assert_eq!(process_markers(&fixture.wire()), ["start"]);
    let (replacement, _) = fixture.provider.ready(&target, &session).await.unwrap();
    assert!(!Arc::ptr_eq(&replacement, &connection));
    assert_eq!(process_markers(&fixture.wire()), ["start", "stop", "start"]);
}
