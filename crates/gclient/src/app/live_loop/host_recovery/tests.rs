use std::io::Write;
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use gobby_terminal::protocol::{
    read_message_async, write_message_async, ClientMessage, ServerMessage, MAX_FRAME_SIZE,
};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::time::Instant;

use super::{HostRecovery, HostRecoveryOutcome};
#[cfg(unix)]
use crate::app::{Backend, Pane};
use crate::app::{PaneId, Workspace};
use crate::daemon::LiveDaemon;
#[cfg(unix)]
use crate::frame_source::{AttachLocator, UnixSocketFrameSource};

#[derive(Clone)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured logs")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A live direct source from a host that answers the handshake on `epoch`.
#[cfg(unix)]
async fn restored_source(epoch: &str) -> UnixSocketFrameSource {
    restored_source_with_host(epoch, "").await.0
}

#[cfg(unix)]
async fn restored_source_with_host(
    epoch: &str,
    frame_socket: &str,
) -> (UnixSocketFrameSource, UnixStream) {
    let (client, mut host) = UnixStream::pair().expect("socket pair");
    let host_epoch = epoch.to_string();
    let host_task = tokio::spawn(async move {
        let _: ClientMessage = read_message_async(&mut host, MAX_FRAME_SIZE)
            .await
            .expect("hello");
        write_message_async(&mut host, &ServerMessage::Welcome { host_epoch })
            .await
            .expect("welcome");
        let _: ClientMessage = read_message_async(&mut host, MAX_FRAME_SIZE)
            .await
            .expect("attach");
        write_message_async(
            &mut host,
            &ServerMessage::Attached {
                created: false,
                host_terminal_id: "terminal-1".into(),
                host_attachment_id: 1,
            },
        )
        .await
        .expect("attached");
        host
    });
    let locator = AttachLocator {
        backend: "native".into(),
        frame_host_epoch: epoch.into(),
        host_terminal_id: "terminal-1".into(),
        frame_socket_path: frame_socket.into(),
    };
    let source = UnixSocketFrameSource::connect_stream(client, &locator, "token", 80, 24)
        .await
        .expect("restored source");
    (source, host_task.await.expect("host handshake"))
}

#[tokio::test]
#[cfg(unix)]
async fn a_restore_for_a_pane_that_moved_epochs_gives_up_as_stale() {
    let logs = stale_restore_logs(false).await;
    assert!(!logs.contains("frame_recovery_completed"), "{logs}");
}

#[tokio::test]
#[cfg(unix)]
async fn a_restore_for_a_closed_pane_gives_up_as_stale() {
    let logs = stale_restore_logs(true).await;
    assert!(!logs.contains("frame_recovery_completed"), "{logs}");
}

#[tokio::test]
#[cfg(unix)]
async fn a_restored_stream_keeps_its_host_attachment() {
    let daemon = LiveDaemon::unconnected("http://127.0.0.1:1", "test-token").unwrap();
    let mut workspace = Workspace::live(daemon);
    let pane = Pane::new(PaneId(1), "terminal-1", Backend::Native, "epoch-1");
    workspace.panes.insert(pane.id, pane);
    let generation = workspace.daemon.generation();
    let recovery = workspace.apply_host_recovery(HostRecovery {
        pane_id: PaneId(1),
        terminal_id: "terminal-1".into(),
        generation,
        epoch: "epoch-1".into(),
        started: Instant::now(),
        outcome: HostRecoveryOutcome::Restored(restored_source("epoch-1").await),
    });
    assert!(recovery.is_none());
    let pane = &workspace.panes[&PaneId(1)];
    assert_eq!(
        pane.frame_source()
            .and_then(|source| source.host_attachment_id()),
        Some(1)
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_native_pane_types_on_its_host_while_the_daemon_is_away() {
    use crate::app::live_loop::{control::send_live_input, jobs::LoopJobs};
    use crate::daemon::Generation;
    use crate::frame_source::{PaneFrameSource, Transport};
    use crate::ui::Chrome;
    use tokio::time::{timeout, Duration};

    let (source, mut host) = restored_source_with_host("epoch-1", "").await;
    let daemon = LiveDaemon::unconnected("http://127.0.0.1:1", "test-token").unwrap();
    let mut workspace = Workspace::live(daemon);
    workspace.daemon_ready = false;
    // The keypress targets the focused pane, which is the pane the grant answers.
    workspace.focus = Some(PaneId(1));
    let mut pane = Pane::new(PaneId(1), "terminal-1", Backend::Native, "epoch-1");
    pane.install_attachment(
        "attachment-1".to_owned(),
        Transport::Direct,
        Generation(0),
        0,
        PaneFrameSource::Direct(source),
    );
    workspace.panes.insert(pane.id, pane);
    let mut jobs = LoopJobs::new(&workspace);
    let mut chrome = Chrome::dark();
    send_live_input(
        &mut workspace,
        &mut chrome,
        &mut jobs,
        PaneId(1),
        b"typed",
        false,
    )
    .expect("a native pane types without the daemon");
    let input = timeout(Duration::from_secs(2), async {
        loop {
            let message: ClientMessage =
                read_message_async(&mut host, MAX_FRAME_SIZE).await.unwrap();
            if let ClientMessage::Input { .. } = message {
                break message;
            }
        }
    })
    .await
    .expect("typed input must reach the host while the daemon is away");
    assert!(matches!(input, ClientMessage::Input { data } if data == b"typed"));
    assert!(chrome.alert_log.is_empty());
}

#[tokio::test]
#[cfg(unix)]
async fn host_reconnect_capacity_defers_without_proxy_fallback() {
    use crate::app::attach::ATTACH_RETRY_BASE;
    use crate::frame_source::{PaneFrameSource, Transport};
    use crate::mock_daemon::MockDaemon;
    use tokio::net::UnixListener;

    let home = tempfile::tempdir_in("/tmp").expect("short socket directory");
    std::fs::write(home.path().join("bootstrap.yaml"), "api_key: home-token\n")
        .expect("fixture API key");
    let selected = home.path().join("selected.yaml");
    std::fs::write(&selected, "api_key: selected-token\n").expect("selected API key");
    let socket = home.path().join("host.sock");
    let listener = UnixListener::bind(&socket).expect("fixture host socket");
    let host = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("host connection");
        let hello: ClientMessage = read_message_async(&mut stream, MAX_FRAME_SIZE)
            .await
            .expect("hello");
        assert!(
            matches!(&hello, ClientMessage::Hello { local_token, .. } if local_token == "selected-token"),
            "the selected bootstrap file supplies the key"
        );
        write_message_async(
            &mut stream,
            &ServerMessage::Welcome {
                host_epoch: "epoch-1".into(),
            },
        )
        .await
        .expect("welcome");
        let attach: ClientMessage = read_message_async(&mut stream, MAX_FRAME_SIZE)
            .await
            .expect("host attach");
        assert!(
            matches!(attach, ClientMessage::AttachTerminal { host_terminal_id, .. }
            if host_terminal_id == "terminal-1")
        );
        write_message_async(
            &mut stream,
            &ServerMessage::Error {
                code: "capacity".into(),
                message: None,
            },
        )
        .await
        .expect("capacity reply");
    });

    let mock = MockDaemon::start("local-token").await;
    let daemon = LiveDaemon::connect(mock.url(), "local-token")
        .await
        .expect("connect mock daemon");
    let generation = daemon.generation();
    let mut workspace = Workspace::live(daemon);
    workspace.daemon_ready = true;
    workspace.gobby_home = Some(home.path().to_owned());
    workspace.select_bootstrap(Some(selected));
    let pane_id = PaneId(1);
    let mut pane = Pane::new(pane_id, "terminal-1", Backend::Native, "epoch-1");
    let (source, _previous_host) = restored_source_with_host("epoch-1", "").await;
    pane.install_attachment(
        "attachment-1".into(),
        Transport::Direct,
        generation,
        0,
        PaneFrameSource::Direct(source),
    );
    pane.remember_host_locator(&AttachLocator {
        backend: "native".into(),
        frame_host_epoch: "epoch-1".into(),
        host_terminal_id: "terminal-1".into(),
        frame_socket_path: socket.to_str().expect("fixture socket path").into(),
    });
    workspace.panes.insert(pane_id, pane);
    workspace.attached_generation.insert(pane_id, generation);
    let (_cancel, recovery) = workspace
        .begin_host_recovery(pane_id)
        .expect("host recovery");
    let recovery = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let recovery = recovery.await;
        host.await.expect("fixture sent capacity");
        recovery
    })
    .await
    .expect("host replied within the test deadline");

    tokio::time::pause();
    let now = Instant::now();
    assert!(
        workspace.apply_host_recovery(recovery).is_none(),
        "host capacity must defer without a proxy fallback"
    );
    let pane = &workspace.panes[&pane_id];
    assert_eq!(pane.attach_retry_at, Some(now + ATTACH_RETRY_BASE));
    assert!(!pane.fallback_in_flight);
    assert!(!workspace.attached_generation.contains_key(&pane_id));
    assert!(!workspace.host_recovering.contains(&pane_id));
}

fn apply_recovery_and_capture(
    workspace: &mut Workspace<LiveDaemon>,
    recovery: HostRecovery,
) -> String {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let writer = LogWriter(Arc::clone(&captured));
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    assert!(workspace.apply_host_recovery(recovery).is_none());
    let bytes = captured.lock().expect("captured logs").clone();
    String::from_utf8(bytes).expect("UTF-8 logs")
}

#[test]
fn closed_host_attempts_record_cancelled_and_failed_giveups() {
    for (outcome, error_class) in [
        (HostRecoveryOutcome::Cancelled, "cancelled"),
        (HostRecoveryOutcome::Failed, "stale"),
    ] {
        let daemon = LiveDaemon::unconnected("http://127.0.0.1:1", "test-token")
            .expect("unconnected daemon handle");
        let mut workspace = Workspace::live(daemon);
        let logs = apply_recovery_and_capture(
            &mut workspace,
            HostRecovery {
                pane_id: PaneId(1),
                terminal_id: "original-terminal".into(),
                generation: crate::daemon::Generation(7),
                epoch: "epoch-1".into(),
                started: Instant::now(),
                outcome,
            },
        );
        let gave_up: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("frame_recovery_gave_up"))
            .collect();
        assert_eq!(gave_up.len(), 1, "{logs}");
        for field in [
            "pane_id=1",
            "terminal_id=original-terminal",
            "generation=7",
            "stage=\"host_reconnect\"",
            "elapsed_ms=",
            error_class,
        ] {
            assert!(gave_up[0].contains(field), "{field} missing from {logs}");
        }
        assert!(!logs.contains("frame_recovery_completed"), "{logs}");
    }
}

#[cfg(unix)]
async fn stale_restore_logs(closed: bool) -> String {
    let daemon = LiveDaemon::unconnected("http://127.0.0.1:1", "test-token")
        .expect("unconnected daemon handle");
    let mut workspace = Workspace::live(daemon);
    // The reconnect began on epoch-1; the pane now expects epoch-2.
    let pane = Pane::new(PaneId(1), "terminal-1", Backend::Native, "epoch-2");
    workspace.panes.insert(pane.id, pane);
    workspace.host_recovering.insert(PaneId(1));
    if closed {
        workspace.panes.remove(&PaneId(1));
    } else {
        // A newer recovery owns the pane's changed epoch and flight slot.
        workspace
            .panes
            .get_mut(&PaneId(1))
            .expect("pane")
            .fallback_in_flight = true;
    }

    let generation = workspace.daemon.generation();
    let logs = apply_recovery_and_capture(
        &mut workspace,
        HostRecovery {
            pane_id: PaneId(1),
            terminal_id: "terminal-1".into(),
            generation,
            epoch: "epoch-1".into(),
            started: Instant::now(),
            outcome: HostRecoveryOutcome::Restored(restored_source("epoch-1").await),
        },
    );

    if !closed {
        assert!(workspace.panes[&PaneId(1)].fallback_in_flight);
        assert!(workspace.host_recovering.contains(&PaneId(1)));
    }

    let gave_up: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("frame_recovery_gave_up"))
        .collect();
    assert_eq!(gave_up.len(), 1, "{logs}");
    for field in [
        "pane_id=1",
        "terminal_id=terminal-1",
        "generation=0",
        "stage=\"host_reconnect\"",
        "error_class=\"stale\"",
        "elapsed_ms=",
    ] {
        assert!(
            gave_up[0].contains(field),
            "{field} missing from {}",
            gave_up[0]
        );
    }
    logs
}
