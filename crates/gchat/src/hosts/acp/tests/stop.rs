use tokio::process::Command;
use tokio::time::timeout;

use super::{AcpCallbacks, AcpClient, Arc, Duration, Scratch, TIMEOUT, Uuid, fs, peer_options};
use crate::hosts::StopOutcome;
use crate::hosts::acp::running::RunningClients;
use crate::ws_turn::TurnIdentity;

const PEER: &str = r#"
set -eu
printf '%s\n' "$$" >> starts
request_id() {
    printf '%s\n' "$1" | sed -n 's/.*"id":[[:space:]]*\([0-9][0-9]*\).*/\1/p'
}
while IFS= read -r frame; do
    case "$frame" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$(request_id "$frame")"
            ;;
        *'"method":"session/new"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$(request_id "$frame")" "$PPID"
            ;;
    esac
done
for attempt in 1 2 3 4 5 6 7 8 9 10; do
    [ ! -f release ] || exit 0
    sleep 0.1
done
"#;

async fn running_peer() -> (Scratch, RunningClients, TurnIdentity, String) {
    let scratch = Scratch(std::env::temp_dir().join(format!("gchat-acp-stop-{}", Uuid::new_v4())));
    fs::create_dir(&scratch.0).expect("create isolated fixture directory");
    let cwd = scratch.0.canonicalize().expect("canonical fixture root");
    let peer = cwd.join("peer.sh");
    fs::write(&peer, PEER).expect("write local ACP peer");
    let client = AcpClient::start(
        peer_options(cwd, vec![peer.into_os_string()], TIMEOUT),
        AcpCallbacks::default(),
    )
    .await
    .expect("initialize local ACP peer");
    let watchdog = client.session_id().expect("new ACP session").0.clone();
    let target = TurnIdentity {
        conversation_id: "conversation".to_owned(),
        project_id: "project".to_owned(),
        session_id: "session".to_owned(),
    };
    let clients = RunningClients::default();
    clients.insert_fixture(target.clone(), client);
    (scratch, clients, target, watchdog)
}

#[tokio::test]
async fn host_stop_without_watchdog_proof_retains_same_child() {
    let (scratch, clients, target, watchdog) = running_peer().await;
    let original = clients.get(&target).expect("provider is running");
    assert!(watchdog.parse::<i32>().expect("fixture watchdog PID") > 1);
    fs::write(scratch.0.join("release"), "").expect("permit local peer exit on EOF");
    assert!(
        Command::new("/bin/kill")
            .args(["-KILL", &watchdog])
            .status()
            .await
            .expect("signal the dedicated fixture watchdog")
            .success()
    );

    for _ in 0..2 {
        let result = timeout(TIMEOUT, clients.stop(&target))
            .await
            .expect("failed stop returns within the deadline");
        assert!(
            result.is_err(),
            "stop claimed success without a watchdog receipt"
        );
        let retained = clients.get(&target).expect("keep unconfirmed provider");
        assert!(Arc::ptr_eq(&original, &retained));
        let retained = retained.lock().await;
        assert_eq!(
            retained.session_id().expect("retain provider identity").0,
            watchdog
        );
    }
    assert_eq!(
        fs::read_to_string(scratch.0.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn host_stop_after_caller_deadline_retries_original_child() {
    let (scratch, clients, target, _) = running_peer().await;
    let original = clients.get(&target).expect("provider is running");
    let first = timeout(Duration::from_millis(25), clients.stop(&target)).await;
    fs::write(scratch.0.join("release"), "").expect("release the waiting ACP peer");
    assert!(
        first.is_err(),
        "the first stop must reach the caller deadline"
    );
    let retained = clients.get(&target).expect("retain timed out provider");
    assert!(Arc::ptr_eq(&original, &retained));

    let retry = timeout(TIMEOUT, clients.stop(&target))
        .await
        .expect("retry settles");
    assert!(matches!(retry, Ok(StopOutcome::Stopped)));
    assert!(clients.get(&target).is_none());
    assert!(matches!(
        clients.stop(&target).await,
        Ok(StopOutcome::AlreadyGone)
    ));
    assert_eq!(
        fs::read_to_string(scratch.0.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}
