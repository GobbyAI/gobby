use super::*;
use crate::app::{Backend, Pane};
use crate::daemon::LiveDaemon;
#[cfg(unix)]
use crate::frame_source::{AttachLocator, UnixSocketFrameSource};
#[cfg(unix)]
use gobby_terminal::protocol::{
    read_message_async, write_message_async, ClientMessage, MAX_FRAME_SIZE,
};
use gobby_terminal::protocol::{ServerMessage, TerminalFrame};
#[cfg(unix)]
use serde_json::json;
#[cfg(unix)]
use tokio::net::UnixStream;

#[cfg(unix)]
async fn retired_direct_attach() -> (Workspace<LiveDaemon>, super::super::DirectAttach) {
    let (workspace, attached, _host) = direct_attach_with_host().await;
    (workspace, attached)
}

#[tokio::test]
#[cfg(unix)]
async fn direct_capacity_defers_only_the_refused_pane() {
    let (received, frame) = capacity_defers_only_the_refused_pane(Transport::Direct).await;
    assert!(matches!(received, ServerMessage::Terminal(received) if received == frame));
}

#[tokio::test]
async fn proxy_capacity_defers_only_the_refused_pane() {
    let (received, frame) = capacity_defers_only_the_refused_pane(Transport::Proxy).await;
    assert!(matches!(received, ServerMessage::Terminal(received) if received == frame));
}

async fn capacity_defers_only_the_refused_pane(
    transport: Transport,
) -> (ServerMessage, TerminalFrame) {
    use crate::app::attach::ATTACH_RETRY_BASE;
    use crate::frame_source::PaneFrameSource;
    use crate::mock_daemon::MockDaemon;

    let live = PaneId(1);
    #[cfg(unix)]
    let (mut workspace, (_, attachment, _, source), mut host) = direct_attach_with_host().await;
    #[cfg(unix)]
    let (attachment, source) = (attachment, PaneFrameSource::Direct(source));
    #[cfg(windows)]
    let (mut workspace, attachment, source) = {
        let daemon = LiveDaemon::unconnected("http://127.0.0.1:1", "test-token")
            .expect("unconnected daemon handle");
        let mut workspace = Workspace::live(daemon);
        workspace.panes.insert(
            live,
            Pane::new(live, "terminal-1", Backend::Native, "epoch-1"),
        );
        let source = crate::frame_source::ScriptedFrameSource::new(Transport::Direct);
        (
            workspace,
            "attachment-1".into(),
            PaneFrameSource::Scripted(source),
        )
    };
    let mock = MockDaemon::start("local-token").await;
    workspace.daemon = LiveDaemon::connect(mock.url(), "local-token")
        .await
        .expect("connect mock daemon");
    workspace.daemon_ready = true;
    let generation = workspace.daemon.generation();

    let pane = workspace.panes.get_mut(&live).expect("live pane");
    pane.tombstones.clear();
    pane.install_attachment(attachment, Transport::Direct, generation, 0, source);
    let refused = PaneId(2);
    let mut pane = Pane::new(refused, "terminal-2", Backend::Native, "epoch-1");
    let request_id = "request-2".to_owned();
    pane.direct_available = transport == Transport::Direct;
    pane.begin_attaching(request_id.clone(), transport, generation);
    pane.fallback_in_flight = true;
    workspace.panes.insert(refused, pane);
    workspace.order.extend([live, refused]);

    let terminal_id = "terminal-2".to_owned();
    let step = match transport {
        Transport::Direct => RecoveryStep::DirectAttached {
            terminal_id,
            request_id,
            outcome: Err(FrameError::AttachRefused {
                code: "capacity".into(),
            }),
        },
        Transport::Proxy => RecoveryStep::Attached {
            terminal_id,
            request_id,
            outcome: Ok(ProxyAttachOutcome::Refused {
                code: "capacity".into(),
                reason: "capacity reached".into(),
            }),
        },
    };
    tokio::time::pause();
    let now = Instant::now();
    let next = workspace
        .apply_frame_recovery(Recovery {
            pane_id: refused,
            generation,
            started: now,
            step,
        })
        .expect("capacity is handled locally");
    assert!(
        next.is_none(),
        "capacity must defer without a proxy fallback"
    );
    let pane = &workspace.panes[&refused];
    assert_eq!(pane.attach_retry_at, Some(now + ATTACH_RETRY_BASE));
    assert!(!pane.fallback_in_flight);
    assert!(!workspace.attached_generation.contains_key(&refused));
    assert!(workspace.start_due_attaches(now, false).is_empty());
    tokio::time::advance(ATTACH_RETRY_BASE).await;
    assert_eq!(workspace.start_due_attaches(Instant::now(), false).len(), 1);
    assert!(workspace.panes[&refused].fallback_in_flight);
    tokio::time::resume();

    let frame = TerminalFrame {
        seq: 1,
        width: 80,
        height: 24,
        full: true,
        bytes: b"still rendering".to_vec(),
    };
    #[cfg(unix)]
    write_message_async(&mut host, &ServerMessage::Terminal(frame.clone()))
        .await
        .expect("send unrelated pane frame");
    #[cfg(windows)]
    workspace
        .panes
        .get_mut(&live)
        .expect("live pane")
        .scripted_source_mut()
        .expect("scripted frame source")
        .queue(ServerMessage::Terminal(frame.clone()));
    let received = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        workspace.recv_pane_frame(live),
    )
    .await
    .expect("unrelated frame arrived")
    .expect("live pane frame");
    assert_eq!(workspace.daemon.generation(), generation);
    assert_eq!(
        workspace.panes[&live].attached_generation(),
        Some(generation)
    );
    (received, frame)
}

#[cfg(unix)]
async fn direct_attach_with_host() -> (
    Workspace<LiveDaemon>,
    super::super::DirectAttach,
    UnixStream,
) {
    let daemon = LiveDaemon::unconnected("http://127.0.0.1:1", "test-token")
        .expect("unconnected daemon handle");
    let mut workspace = Workspace::live(daemon);
    let generation = workspace.daemon.generation();
    let mut pane = Pane::new(PaneId(1), "terminal-1", Backend::Native, "epoch-1");
    pane.begin_attaching("request-1".into(), Transport::Direct, generation);
    pane.tombstones.insert("retired-attachment".into());
    workspace.panes.insert(pane.id, pane);
    let locator = AttachLocator {
        backend: "native".into(),
        frame_host_epoch: "epoch-1".into(),
        host_terminal_id: "terminal-1".into(),
        frame_socket_path: String::new(),
    };
    let (client, mut host) = UnixStream::pair().expect("socket pair");
    let host_task = tokio::spawn(async move {
        let _: ClientMessage = read_message_async(&mut host, MAX_FRAME_SIZE)
            .await
            .expect("hello");
        write_message_async(
            &mut host,
            &ServerMessage::Welcome {
                host_epoch: "epoch-1".into(),
            },
        )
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
    let source = UnixSocketFrameSource::connect_stream(client, &locator, "token", 80, 24)
        .await
        .expect("direct source");
    let host = host_task.await.expect("host handshake");
    (
        workspace,
        (json!({}), "retired-attachment".into(), locator, source),
        host,
    )
}

#[tokio::test]
#[cfg(unix)]
async fn daemon_errors_never_retire_a_live_host_stream() {
    assert_eq!(deliver_after_daemon_failure("frame").await, b"still typing");
}

#[tokio::test]
#[cfg(unix)]
async fn failed_daemon_registration_never_retires_a_live_host_stream() {
    assert_eq!(
        deliver_after_daemon_failure("reregister").await,
        b"still typing"
    );
}

#[cfg(unix)]
async fn deliver_after_daemon_failure(failure: &str) -> Vec<u8> {
    let (mut workspace, (_, attachment, locator, source), mut host) =
        direct_attach_with_host().await;
    let generation = workspace.daemon.generation();
    let pane = workspace.panes.get_mut(&PaneId(1)).expect("pane");
    pane.tombstones.clear();
    pane.install_attachment(
        attachment,
        Transport::Direct,
        generation,
        0,
        crate::frame_source::PaneFrameSource::Direct(source),
    );
    pane.remember_host_locator(&locator);
    let host_attachment = pane.frame_source().unwrap().host_attachment_id();
    let error = FrameError::Daemon("Daemon unavailable.".into());
    let next = if failure == "frame" {
        assert!(
            workspace
                .begin_host_frame_recovery(PaneId(1), &error)
                .is_none(),
            "a daemon error is not a host socket failure"
        );
        workspace
            .begin_frame_recovery(PaneId(1), &error)
            .expect("ignore daemon error")
    } else {
        workspace.host_recovered.insert(PaneId(1));
        workspace
            .panes
            .get_mut(&PaneId(1))
            .unwrap()
            .fallback_in_flight = true;
        workspace
            .apply_frame_recovery(Recovery {
                pane_id: PaneId(1),
                generation,
                started: Instant::now(),
                step: RecoveryStep::Reregistered {
                    terminal_id: "terminal-1".into(),
                    outcome: Err(error),
                },
            })
            .expect("failed metadata registration")
    };
    assert!(
        next.is_none(),
        "{failure}: a daemon failure must not start a detach or proxy attach"
    );
    let pane = workspace.panes.get_mut(&PaneId(1)).unwrap();
    assert!(pane.is_live(), "{failure}: direct pane remains live");
    assert_eq!(pane.transport(), Some(Transport::Direct));
    assert_eq!(
        pane.frame_source().unwrap().host_attachment_id(),
        host_attachment
    );
    pane.send_host_input(b"still typing", false)
        .expect("retained host input");
    tokio::time::timeout(std::time::Duration::from_millis(1500), async {
        loop {
            let message: ClientMessage =
                read_message_async(&mut host, MAX_FRAME_SIZE).await.unwrap();
            if let ClientMessage::Input { data } = message {
                break data;
            }
        }
    })
    .await
    .expect("daemon failure adds no wait before host input")
}

#[tokio::test]
#[cfg(unix)]
async fn a_direct_recovery_with_a_retired_attachment_is_not_current() {
    let (workspace, outcome) = retired_direct_attach().await;
    let step = RecoveryStep::DirectAttached {
        terminal_id: "terminal-1".into(),
        request_id: "request-1".into(),
        outcome: Ok(outcome),
    };
    assert!(!workspace.step_is_current(PaneId(1), workspace.daemon.generation(), &step));
}

#[tokio::test]
#[cfg(unix)]
async fn finishing_a_direct_attach_refuses_a_retired_attachment() {
    let (mut workspace, outcome) = retired_direct_attach().await;
    let generation = workspace.daemon.generation();
    assert!(workspace.finish_direct_attach(PaneId(1), generation, Ok(outcome)));
    let pane = &workspace.panes[&PaneId(1)];
    assert_ne!(pane.attachment_id(), "retired-attachment");
    assert_eq!(
        pane.status_message(),
        Some("attachment_reused: daemon reused a tombstoned attachment id")
    );
    assert!(!pane.live);
}

#[tokio::test]
#[cfg(unix)]
async fn a_retired_direct_result_finishes_only_its_own_flight() {
    for request_id in ["request-1", "superseded-request"] {
        let (mut workspace, outcome) = retired_direct_attach().await;
        workspace
            .panes
            .get_mut(&PaneId(1))
            .expect("pane")
            .fallback_in_flight = true;
        let generation = workspace.daemon.generation();
        let next = workspace
            .apply_frame_recovery(Recovery {
                pane_id: PaneId(1),
                generation,
                started: Instant::now(),
                step: RecoveryStep::DirectAttached {
                    terminal_id: "terminal-1".into(),
                    request_id: request_id.into(),
                    outcome: Ok(outcome),
                },
            })
            .expect("apply recovery");
        assert!(next.is_none());
        let pane = &workspace.panes[&PaneId(1)];
        assert_ne!(pane.attachment_id(), "retired-attachment");
        assert_eq!(pane.fallback_in_flight, request_id != "request-1");
        if request_id == "request-1" {
            assert_eq!(
                pane.status_message(),
                Some("attachment_reused: daemon reused a tombstoned attachment id")
            );
        }
    }
}
