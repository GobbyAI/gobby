use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};

use super::*;
use crate::hosts::StopOutcome;
use crate::ws_turn::TurnRequest;

const WAIT_FOR_FIXTURE: Duration = Duration::from_secs(8);
const STILL_STOPPING: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
enum ConnectPhase {
    Start,
    Resume,
    StreamReconnect,
    SwitchReconnect,
    RuntimeStopReconnect,
}

impl ConnectPhase {
    fn reconnect(self) -> bool {
        matches!(
            self,
            Self::StreamReconnect | Self::SwitchReconnect | Self::RuntimeStopReconnect
        )
    }
}

#[tokio::test]
async fn cancelled_thread_start_keeps_the_child_until_checked_stop() -> Result<()> {
    let receipt = cancellation_receipt(ConnectPhase::Start).await?;
    assert!(receipt.child_reaped_before_replacement);
    assert_eq!(receipt.cleanup_count, 1);
    Ok(())
}

#[tokio::test]
async fn cancelled_thread_resume_keeps_the_child_until_checked_stop() -> Result<()> {
    let receipt = cancellation_receipt(ConnectPhase::Resume).await?;
    assert!(receipt.child_reaped_before_replacement);
    assert_eq!(receipt.cleanup_count, 1);
    Ok(())
}

#[tokio::test]
async fn cancelled_stream_reconnect_keeps_the_child_until_checked_stop() -> Result<()> {
    let receipt = cancellation_receipt(ConnectPhase::StreamReconnect).await?;
    assert!(receipt.child_reaped_before_replacement);
    assert_eq!(receipt.cleanup_count, 2);
    Ok(())
}

#[tokio::test]
async fn cancelled_model_switch_reconnect_keeps_the_child_until_checked_stop() -> Result<()> {
    let receipt = cancellation_receipt(ConnectPhase::SwitchReconnect).await?;
    assert!(receipt.child_reaped_before_replacement);
    assert_eq!(receipt.cleanup_count, 2);
    assert_eq!(receipt.model_after_cancel.as_deref(), Some("fixture-model"));
    Ok(())
}

#[tokio::test]
async fn stop_during_reconnect_allows_the_next_codex_turn() -> Result<()> {
    assert!(
        cancellation_receipt(ConnectPhase::RuntimeStopReconnect)
            .await?
            .child_reaped_before_replacement
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_codex_prepare_cleans_its_sandbox_without_spawning() -> Result<()> {
    let entering = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let cleanup_count = Arc::new(AtomicUsize::new(0));
    let prepare: SandboxPrepare = Arc::new({
        let entering = entering.clone();
        let release = release.clone();
        let cleanup_count = cleanup_count.clone();
        move |request| {
            let entering = entering.clone();
            let release = release.clone();
            let cleanup_count = cleanup_count.clone();
            Box::pin(async move {
                entering.notify_one();
                release.notified().await;
                Ok(gobby_core::acp::SandboxLaunch {
                    argv: request.argv,
                    environment_overlay: ChildEnvironment::new(),
                    cleanup: Box::new(move || {
                        cleanup_count.fetch_add(1, Ordering::SeqCst);
                    }),
                })
            })
        }
    });
    let fixture = Fixture::with_launch(
        COMPLETED,
        None,
        FixtureLaunch {
            sandbox_prepare: Some(prepare),
            ..FixtureLaunch::default()
        },
    );
    *fixture.output.ports.sandbox_policy.lock().unwrap() = Some(json!({"backend":"srt"}));
    let (request, launch) = launch_request(&fixture).await?;
    tokio::select! {
        result = tokio::time::timeout(WAIT_FOR_FIXTURE, entering.notified()) => result?,
        _ = fixture.provider.start(&request, launch) => anyhow::bail!("sandbox prepare completed early"),
    }
    let stop = fixture.provider.stop(&request.target);
    tokio::pin!(stop);
    assert!(
        tokio::time::timeout(STILL_STOPPING, &mut stop)
            .await
            .is_err()
    );
    release.notify_one();
    assert!(matches!(
        tokio::time::timeout(WAIT_FOR_FIXTURE, stop)
            .await?
            .map_err(anyhow::Error::msg)?,
        StopOutcome::Stopped
    ));
    assert!(fixture.wire().is_empty());
    assert_eq!(cleanup_count.load(Ordering::SeqCst), 1);
    Ok(())
}

struct CancelReceipt {
    child_reaped_before_replacement: bool,
    cleanup_count: usize,
    model_after_cancel: Option<String>,
}

async fn cancellation_receipt(phase: ConnectPhase) -> Result<CancelReceipt> {
    let cleanup_count = Arc::new(AtomicUsize::new(0));
    let cleanup = cleanup_count.clone();
    let prepare: SandboxPrepare = Arc::new(move |request| {
        let cleanup = cleanup.clone();
        Box::pin(async move {
            Ok(gobby_core::acp::SandboxLaunch {
                argv: request.argv,
                environment_overlay: ChildEnvironment::new(),
                cleanup: Box::new(move || {
                    cleanup.fetch_add(1, Ordering::SeqCst);
                }),
            })
        })
    });
    let held_launch = if phase.reconnect() { 2 } else { 1 };
    let before_thread_reply = format!(
        r#"
            if [ "$(/usr/bin/grep -c '^start$' "$wire")" -eq {held_launch} ]; then
                trap 'while [ ! -f "$root/allow-reap" ]; do /bin/sleep 0.01; done; exit 0' TERM
                printf '%s\n' "$$" > "$root/held-pid"
                while [ ! -f "$root/allow-reap" ]; do /bin/sleep 0.01; done
            elif [ -f "$root/held-pid" ] && kill -0 "$(cat "$root/held-pid")" 2>/dev/null; then
                printf 'overlapping child\n' >> "$wire"
            fi
        "#
    );
    let fixture = Fixture::scripted_with_launch(
        COMPLETED,
        matches!(phase, ConnectPhase::Resume).then_some("thread-a"),
        Some("user"),
        &before_thread_reply,
        "",
        "turn-a",
        FixtureLaunch {
            sandbox_prepare: Some(prepare),
            ..FixtureLaunch::default()
        },
    );
    *fixture.output.ports.sandbox_policy.lock().unwrap() = Some(json!({"backend":"srt"}));
    let (mut request, launch) = launch_request(&fixture).await?;
    let identity = request.target.clone();
    if phase.reconnect() {
        finished(fixture.turn()).await;
        let session = fixture.provider.session(&identity).unwrap();
        let mut state = session.state.lock().await;
        state.model = Some("fixture-model".into());
        state.connection.retired.store(true, Ordering::Release);
    }
    let held_pid = fixture.root.join("held-pid");
    let release = ReleaseReap(fixture.root.join("allow-reap"));
    let mut drive_connect = Box::pin(async {
        match phase {
            ConnectPhase::Start | ConnectPhase::Resume => {
                let _ = fixture.provider.start(&request, launch).await;
                None
            }
            ConnectPhase::StreamReconnect | ConnectPhase::RuntimeStopReconnect => {
                Some(fixture.turn().await)
            }
            ConnectPhase::SwitchReconnect => {
                let _ = fixture
                    .provider
                    .switch_model(&identity, "fixture-next-model")
                    .await;
                None
            }
        }
    });
    let pid = tokio::time::timeout(WAIT_FOR_FIXTURE, async {
        tokio::select! {
            _ = &mut drive_connect => anyhow::bail!("connect completed before its held thread response"),
            pid = async {
                loop {
                    if let Ok(value) = fs::read_to_string(&held_pid)
                        && let Ok(pid) = value.trim().parse::<u32>()
                    {
                        break pid;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => Ok(pid),
        }
    }).await.context("the local provider did not hold thread creation")??;
    if matches!(phase, ConnectPhase::RuntimeStopReconnect) {
        let connection = gobby_core::family::websocket::WsConnection {
            id: WsConnectionId::new(1),
            caller: Caller::BreakGlass,
            sender: fixture.output.clone(),
        };
        let frame = json!({"conversation_id": ID, "request_id": "stop-reconnect"});
        tokio::time::timeout(
            WAIT_FOR_FIXTURE,
            fixture
                .runtime
                .handle_turn(&connection, "stop_chat", &frame),
        )
        .await?
        .context("runtime must handle Stop")?
        .map_err(|_| anyhow::anyhow!("fixture Stop must accept frames"))?;
        assert_eq!(drive_connect.await, Some(CallerTurnEnd::Interrupted));
        drop(release);
        assert_eq!(
            tokio::time::timeout(WAIT_FOR_FIXTURE, fixture.turn()).await?,
            CallerTurnEnd::Finished
        );
        let wire = fixture.wire();
        let reaped = !process_exists(pid) && !wire.contains("overlapping child");
        assert_eq!(wire.lines().filter(|line| *line == "start").count(), 3);
        fixture
            .provider
            .stop(&identity)
            .await
            .map_err(anyhow::Error::msg)?;
        return Ok(CancelReceipt {
            child_reaped_before_replacement: reaped,
            cleanup_count: cleanup_count.load(Ordering::SeqCst),
            model_after_cancel: None,
        });
    }
    drop(drive_connect);
    let (_, launch) = launch_request(&fixture).await?;
    assert!(
        !matches!(
            tokio::time::timeout(STILL_STOPPING, fixture.provider.stop(&identity)).await,
            Ok(Ok(_))
        ),
        "stop confirmed while the held Codex child was still alive"
    );
    assert!(process_exists(pid));
    assert_eq!(cleanup_count.load(Ordering::SeqCst), held_launch - 1);
    let model_after_cancel = match fixture.provider.session(&identity) {
        Some(session) => session.state.lock().await.model.clone(),
        None => None,
    };
    assert!(
        !matches!(
            tokio::time::timeout(STILL_STOPPING, fixture.provider.start(&request, launch)).await,
            Ok(Ok(_))
        ),
        "a replacement Codex child started before confirmed reap"
    );
    assert_eq!(
        fixture
            .wire()
            .lines()
            .filter(|line| *line == "start")
            .count(),
        held_launch
    );

    drop(release);
    let stop = tokio::time::timeout(WAIT_FOR_FIXTURE, fixture.provider.stop(&identity))
        .await
        .context("stop must confirm the held child under the Codex response deadline")?
        .map_err(anyhow::Error::msg)?;
    let child_reaped_before_replacement =
        matches!(stop, StopOutcome::Stopped) && !process_exists(pid);
    let cleanup_count = cleanup_count.load(Ordering::SeqCst);
    request.request_id = "replacement-connect".into();
    let (_, launch) = launch_request(&fixture).await?;
    tokio::time::timeout(WAIT_FOR_FIXTURE, fixture.provider.start(&request, launch))
        .await
        .context("replacement must start after the checked stop")?
        .map_err(anyhow::Error::msg)?;
    fixture
        .provider
        .stop(&identity)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(CancelReceipt {
        child_reaped_before_replacement,
        cleanup_count,
        model_after_cancel,
    })
}

async fn launch_request(fixture: &Fixture) -> Result<(TurnRequest, ProviderLaunch)> {
    let request = TurnRequest {
        target: target(),
        request_id: "first-connect".into(),
        message_id: None,
        provider: Some("codex".into()),
        model: Some("fixture-model".into()),
        content: "fixture prompt".into(),
        content_blocks: Vec::new(),
        pending: None,
        live_config: None,
        injected_context: None,
    };
    let ports = &fixture.output.ports;
    let row = ports
        .read(ID, Some(SESSION))
        .await
        .map_err(anyhow::Error::msg)?
        .unwrap();
    let launch = ports
        .launch("codex", &request, &row)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok((request, launch))
}

struct ReleaseReap(PathBuf);

impl Drop for ReleaseReap {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "");
    }
}

fn process_exists(pid: u32) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("query the local test child")
        .success()
}
