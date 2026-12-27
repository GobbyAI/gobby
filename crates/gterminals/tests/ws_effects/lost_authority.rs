//! A resize after the daemon lost its lease, and a size record refused behind a resized host.

use super::*;

struct Held {
    fixture: Fixture,
    holder: Client,
    id: Value,
    probe: Arc<SizingProbe>,
    commands: mpsc::UnboundedReceiver<ClientMessage>,
    /// The host's end of the relay, which ends the attachment when it is dropped.
    streams: VecDeque<mpsc::UnboundedSender<HostFrame>>,
}

/// One attachment that holds control of a 24x80 terminal.
async fn held() -> Held {
    let (mut effects, streams) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let probe = Arc::new(SizingProbe::default());
    *probe.dimensions.lock().expect("dimensions") = Some((24, 80));
    effects.sizing = Some(Arc::clone(&probe));
    let commands = effects.frame_commands().pop().expect("frame commands");
    let fixture = Fixture::new(effects);
    let mut holder = Client::new(1);
    let id = writing_attachment(&fixture, &mut holder, "proxy").await;
    Held {
        fixture,
        holder,
        id,
        probe,
        commands,
        streams,
    }
}

impl Held {
    async fn resize(&self, rows: u16, cols: u16) {
        let size = json!({"attachment_id": self.id, "rows": rows, "cols": cols});
        self.fixture
            .send(&self.holder, "terminal_resize", size)
            .await;
    }

    fn host_resizes(&self) -> Vec<(u16, u16)> {
        self.probe.commands.lock().expect("host commands").clone()
    }

    fn recorded(&self) -> Option<(u16, u16)> {
        *self.probe.dimensions.lock().expect("dimensions")
    }
}

#[tokio::test]
async fn a_resize_after_the_loss_reaches_no_host_and_is_answered_as_an_error() {
    let mut held = held().await;
    held.resize(30, 96).await;
    assert!(matches!(
        held.commands.try_recv(),
        Ok(ClientMessage::SetViewport { rows: 30, cols: 96 })
    ));
    assert_eq!(held.host_resizes(), [(30, 96)]);
    held.probe.authority_lost.store(true, Ordering::Relaxed);

    held.resize(40, 120).await;

    assert!(
        held.commands.try_recv().is_err(),
        "a refused resize sent the host a viewport"
    );
    assert_eq!(held.host_resizes(), [(30, 96)]);
    assert_eq!(held.recorded(), Some((30, 96)));
    let reply = held.holder.frames.try_recv().expect("an error reply");
    assert_eq!(reply["type"], "terminal_error");
    assert_eq!(reply["code"], "runtime_unavailable");
}

#[tokio::test]
async fn a_size_refused_after_the_host_was_resized_is_reported() {
    let mut held = held().await;
    held.probe.refuse_records.store(true, Ordering::Relaxed);

    held.resize(30, 96).await;

    assert_eq!(held.host_resizes(), [(30, 96)], "the host was resized once");
    assert_eq!(held.recorded(), Some((24, 80)));
    let reply = held.holder.frames.try_recv().expect("an error reply");
    assert_eq!(reply["type"], "terminal_error");
    assert_eq!(reply["code"], "indeterminate_backend");
}

#[tokio::test]
async fn a_detach_after_the_loss_still_ends_the_attachment() {
    let mut held = held().await;
    held.probe.authority_lost.store(true, Ordering::Relaxed);

    let request = json!({"attachment_id": held.id});
    held.fixture
        .send(&held.holder, "terminal_detach", request)
        .await;

    let detached = std::iter::from_fn(|| held.holder.frames.try_recv().ok())
        .find(|frame| frame["type"] == "terminal_detach_result")
        .expect("a detach reply");
    assert_eq!(detached["success"], true, "{detached}");
    assert!(held.streams[0].is_closed(), "the host stream is dropped");
}

#[tokio::test]
async fn the_teardown_after_the_loss_still_ends_the_attachment() {
    let held = held().await;
    held.probe.authority_lost.store(true, Ordering::Relaxed);

    held.fixture.lease.settle().await;

    assert!(held.streams[0].is_closed(), "the host stream is dropped");
    let left = held.fixture.lease.registry().close_admission().await;
    assert!(left.is_empty(), "{left:?}");
}
