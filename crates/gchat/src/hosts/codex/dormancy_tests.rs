use std::process::Command;
use std::sync::atomic::Ordering;

use super::*;
use crate::hosts::StopOutcome;
use crate::turn_output::TurnStreamError;
use crate::ws_turn::{TurnRequest, TurnSession};

const MARKER_PATH: &str = "GOBBY_CODEX_TEST_DORMANCY_MARKER";
const STUBBORN: &str = r#"trap '' TERM
printf '%s\n' "$$" > "$root/stubborn-pid"
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'
while :; do sleep 0.02; done"#;

#[tokio::test]
async fn default_registry_and_nonabsolute_executable_refuse_without_launching_codex() {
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
            "{module}::default_registry_and_nonabsolute_executable_refuse_without_launching_codex"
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
    for executable in [None, Some(""), Some("codex")] {
        let mut fixture = Fixture::new(":", Some("thread-a"));
        let ports = fixture.output.ports.clone();
        let hosts = match executable {
            None => ChatHosts::new(ports.clone()),
            Some(executable) => ChatHosts::with_providers(
                ports.clone(),
                HashMap::from([(
                    "codex",
                    Arc::new(Host::new(executable.into(), None)) as Arc<dyn ProviderHost>,
                )]),
            ),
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

async fn start_provider(fixture: &Fixture) -> Result<TurnSession, String> {
    let request = TurnRequest {
        target: target(),
        request_id: "fixture-start-retry".into(),
        message_id: None,
        provider: Some("codex".into()),
        model: None,
        content: String::new(),
        content_blocks: Vec::new(),
        pending: None,
        live_config: None,
        injected_context: None,
    };
    let ports = &fixture.output.ports;
    let row = ports.read(ID, Some(SESSION)).await.unwrap().unwrap();
    let launch = ports.launch("codex", &request, &row).await.unwrap();
    fixture.provider.start(&request, launch).await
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
    assert!(start_provider(&fixture).await.is_err());
    finished(fixture.turn()).await;
    assert_eq!(
        fixture.wire().matches("\"method\":\"turn/start\"").count(),
        1
    );
    assert_eq!(process_markers(&fixture.wire()), ["start"]);
    assert!(matches!(
        fixture.provider.stop(&target).await,
        Ok(StopOutcome::Stopped)
    ));
    assert_eq!(process_markers(&fixture.wire()), ["start", "stop"]);
    assert!(start_provider(&fixture).await.is_ok());
    assert_eq!(process_markers(&fixture.wire()), ["start", "stop", "start"]);
}

#[tokio::test]
async fn cancelled_stop_keeps_the_original_process_until_retry_reaps_it() {
    let fixture = Fixture::new(STUBBORN, None);
    finished(fixture.turn()).await;
    let target = target();
    let session = fixture.provider.session(&target).unwrap();
    let pid: u32 = fs::read_to_string(fixture.root.join("stubborn-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stopped = tokio::time::timeout(Duration::from_millis(30), fixture.provider.stop(&target));
    assert!(stopped.await.is_err());
    assert!(Arc::ptr_eq(
        &fixture.provider.session(&target).unwrap(),
        &session
    ));
    assert!(start_provider(&fixture).await.is_err());
    assert!(matches!(
        tokio::time::timeout(LIMIT, fixture.provider.stop(&target)).await,
        Ok(Ok(StopOutcome::Stopped))
    ));
    let probe = Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .output()
        .unwrap();
    assert!(
        !probe.status.success(),
        "fixture process {pid} is still present"
    );
    assert_eq!(process_markers(&fixture.wire()), ["start"]);
    assert!(matches!(
        fixture.provider.stop(&target).await,
        Ok(StopOutcome::AlreadyGone)
    ));
}

#[tokio::test]
async fn serving_stop_reaps_codex_before_its_graceful_stop_deadline() {
    let fixture = Fixture::new(STUBBORN, None);
    finished(fixture.turn()).await;
    let target = target();
    let pid: u32 = fs::read_to_string(fixture.root.join("stubborn-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let alive = || gobby_core::process_identity::table::is_alive(pid);
    assert!(alive(), "fixture owns a live Codex child");
    let cutoff = tokio::time::Instant::now() + Duration::from_secs(2);
    let stopped =
        tokio::time::timeout_at(cutoff, fixture.provider.stop_serving(&target, cutoff)).await;
    let child_gone = !alive();

    tokio::time::timeout(LIMIT, fixture.provider.stop(&target))
        .await
        .expect("fixture cleanup returns")
        .expect("fixture cleanup confirms exit");
    assert!(!alive(), "fixture cleanup reaps the child");

    stopped
        .expect("serving stop finishes before the Codex cutoff")
        .expect("serving stop confirms Codex exit");
    assert!(child_gone, "Codex child survived serving stop");
    assert_eq!(process_markers(&fixture.wire()), ["start"]);
}

#[tokio::test]
async fn serving_stop_reaps_codex_descendants() {
    let fixture = Fixture::scripted(
        COMPLETED,
        None,
        Some("user"),
        r#"
(
    remaining=400
    while [ "$remaining" -gt 0 ] && [ ! -e "$root/release-descendant" ]; do
        sleep 0.05
        remaining=$((remaining - 1))
    done
) </dev/null >/dev/null 2>&1 &
printf '%s\n' "$!" > "$root/descendant-pid"
"#,
        "",
        "turn-a",
    );
    finished(fixture.turn()).await;
    assert_eq!(
        fixture.wire().matches("\"method\":\"turn/start\"").count(),
        1
    );
    let pid: u32 = fs::read_to_string(fixture.root.join("descendant-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let alive = || gobby_core::process_identity::table::is_alive(pid);
    assert!(alive(), "fixture owns a live Codex descendant");

    let target = target();
    let cutoff = tokio::time::Instant::now() + Duration::from_secs(2);
    let stopped =
        tokio::time::timeout_at(cutoff, fixture.provider.stop_serving(&target, cutoff)).await;
    let descendant_survived = alive();

    fs::write(fixture.root.join("release-descendant"), []).unwrap();
    tokio::time::timeout(LIMIT, fixture.provider.stop(&target))
        .await
        .expect("fixture cleanup returns")
        .expect("fixture cleanup confirms Codex exit");
    tokio::time::timeout(LIMIT, async {
        let mut probe = tokio::time::interval(Duration::from_millis(5));
        while alive() {
            probe.tick().await;
        }
    })
    .await
    .expect("fixture descendant exited");

    stopped
        .expect("serving stop finishes before the Codex cutoff")
        .expect("serving stop confirms Codex exit");
    assert!(
        !descendant_survived,
        "Codex descendant survived serving stop"
    );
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
