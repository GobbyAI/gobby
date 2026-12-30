use tokio::process::Command;
use tokio::time::timeout;

use super::{
    AcpCallbacks, AcpClient, AcpLaunchOptions, Arc, Duration, PreToolCallback, PromptInput,
    Scratch, TIMEOUT, Uuid, fs, peer_options,
};
use crate::hosts::StopOutcome;
use crate::hosts::acp::running::{RunningClient, RunningClients};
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
            if [ "${1-}" = hold-start ]; then
                attempts=0
                while [ ! -f start-release ] && [ "$attempts" -lt 100 ]; do
                    attempts=$((attempts + 1))
                    sleep 0.1
                done
            fi
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1}}\n' "$(request_id "$frame")"
            ;;
        *'"method":"session/new"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$(request_id "$frame")" "$PPID"
            ;;
        *'"method":"session/prompt"'*)
            : > prompt-entered
            ;;
        *'"method":"session/cancel"'*)
            : > cancel-received
            ;;
    esac
done
for attempt in 1 2 3 4 5 6 7 8 9 10; do
    [ ! -f release ] || exit 0
    sleep 0.1
done
"#;

fn fixture(hold_start: bool) -> (Scratch, AcpLaunchOptions, TurnIdentity) {
    let scratch = Scratch(std::env::temp_dir().join(format!("gchat-acp-stop-{}", Uuid::new_v4())));
    fs::create_dir(&scratch.0).expect("create isolated fixture directory");
    let cwd = scratch.0.canonicalize().expect("canonical fixture root");
    let peer = cwd.join("peer.sh");
    fs::write(&peer, PEER).expect("write local ACP peer");
    let mut args = vec![peer.into_os_string()];
    if hold_start {
        args.push("hold-start".into());
    }
    let target = TurnIdentity {
        conversation_id: "conversation".to_owned(),
        project_id: "project".to_owned(),
        session_id: "session".to_owned(),
    };
    (scratch, peer_options(cwd, args, TIMEOUT), target)
}

async fn start_peer(options: AcpLaunchOptions) -> Result<(RunningClient, String), String> {
    let client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .map_err(|error| error.to_string())?;
    let watchdog = client.session_id().ok_or("new ACP session")?.0.clone();
    Ok((
        RunningClient {
            client,
            retiring: false,
            launch: None,
        },
        watchdog,
    ))
}

async fn running_peer() -> (Scratch, Arc<RunningClients>, TurnIdentity, String) {
    let (scratch, options, target) = fixture(false);
    let clients = Arc::new(RunningClients::default());
    let watchdog = clients
        .start(target.clone(), move |_| start_peer(options))
        .await
        .expect("launch peer");
    (scratch, clients, target, watchdog)
}

async fn observe_file(scratch: &Scratch, name: &str) {
    timeout(TIMEOUT, async {
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        while !scratch.0.join(name).is_file() {
            tick.tick().await;
        }
    })
    .await
    .expect("local ACP fixture reached the barrier");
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
            retained
                .as_ref()
                .unwrap()
                .client
                .session_id()
                .expect("retain provider identity")
                .0,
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

#[tokio::test]
async fn host_stop_cancels_a_prompt_that_never_completes() {
    let (scratch, clients, target, _) = running_peer().await;
    let slot = clients.get(&target).expect("provider is running");
    let callback: PreToolCallback = Arc::new(|_| Box::pin(async { Ok(None) }));
    let mut prompt = slot
        .lock()
        .await
        .as_mut()
        .unwrap()
        .client
        .send_with_scoped_permissions(PromptInput::Text("wait".into()), callback)
        .await
        .expect("send the pending prompt");
    let pending = tokio::spawn(async move { prompt.next().await });
    observe_file(&scratch, "prompt-entered").await;
    assert!(!pending.is_finished());
    fs::write(scratch.0.join("release"), "").expect("allow exit after standard input closes");
    let result = timeout(TIMEOUT, clients.stop(&target))
        .await
        .expect("bounded stop");
    assert!(matches!(result, Ok(StopOutcome::Stopped)));
    assert!(scratch.0.join("cancel-received").is_file());
    let _ = timeout(TIMEOUT, pending)
        .await
        .expect("pending prompt retires")
        .expect("join prompt task");
    assert_eq!(
        fs::read_to_string(scratch.0.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn host_stop_sees_a_reserved_start_and_duplicate_never_launches() {
    let (scratch, options, target) = fixture(true);
    let clients = Arc::new(RunningClients::default());
    let starting = {
        let clients = clients.clone();
        let target = target.clone();
        tokio::spawn(async move { clients.start(target, move |_| start_peer(options)).await })
    };
    observe_file(&scratch, "starts").await;
    let original = clients
        .get(&target)
        .expect("register the launch before spawn");
    let duplicate = clients
        .start::<(), _>(target.clone(), |_| async { panic!("duplicate launch ran") })
        .await;
    assert!(duplicate.is_err());
    let first = timeout(Duration::from_millis(25), clients.stop(&target)).await;
    assert!(
        first.is_err(),
        "stop cannot report absence during initialization"
    );
    assert!(Arc::ptr_eq(&original, &clients.get(&target).unwrap()));
    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());
    fs::write(scratch.0.join("start-release"), "").expect("release initialize response");
    fs::write(scratch.0.join("release"), "").expect("allow provider exit");
    let stopped = timeout(TIMEOUT, clients.stop(&target))
        .await
        .expect("stop settles after startup");
    assert!(matches!(stopped, Ok(StopOutcome::Stopped)));
    assert!(clients.get(&target).is_none());
    assert_eq!(
        fs::read_to_string(scratch.0.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn stale_retirement_cannot_remove_a_replacement() {
    let (scratch, clients, target, _) = running_peer().await;
    let original = clients.get(&target).unwrap();
    fs::write(scratch.0.join("release"), "").expect("allow provider exit");
    assert!(matches!(
        clients.stop(&target).await,
        Ok(StopOutcome::Stopped)
    ));
    let (replacement, options, _) = fixture(false);
    clients
        .start(target.clone(), move |_| start_peer(options))
        .await
        .expect("launch replacement");
    let current = clients.get(&target).unwrap();
    assert!(matches!(
        clients.retire(&target, &original),
        StopOutcome::AlreadyGone
    ));
    assert!(Arc::ptr_eq(&current, &clients.get(&target).unwrap()));
    fs::write(replacement.0.join("release"), "").expect("allow replacement exit");
    assert!(matches!(
        clients.stop(&target).await,
        Ok(StopOutcome::Stopped)
    ));
}
