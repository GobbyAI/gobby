//! Test-only relay for otherwise ordinary control calls to an isolated gterm.
use super::*;
use gobby_daemon::nodes::agents::host::HostControl;
use gobby_daemon::nodes::agents::launch::LaunchFailure;
use gobby_terminals::control::SpawnRequest;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    RejectPrepare,
    CancelAfterPrepare,
    DropReserveReply,
    DropPrepareReply(Option<RecoveryView>),
    SilentReserve,
    SilentPrepare,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryView {
    OtherEpoch,
    Committed,
    OtherReservation,
}

#[derive(Default)]
struct Trace {
    methods: StdMutex<Vec<String>>,
    reservation: StdMutex<Option<String>>,
    prepare_reply_lost: AtomicBool,
    faulted: Notify,
    resume: Notify,
}

struct RealHost {
    home: PathBuf,
    trace: Arc<Trace>,
    relay: JoinHandle<()>,
    _child: tokio::process::Child,
}

impl RealHost {
    async fn start(node_home: PathBuf, fault: Fault) -> Result<Self> {
        let home = node_home.parent().context("node fixture root")?.join("h");
        fs::create_dir(&home)?;
        let child = start_reservation_test_host(home.clone()).await?;
        fs::copy(
            home.join("gterm-control.token"),
            node_home.join("gterm-control.token"),
        )?;
        let listener = UnixListener::bind(node_home.join("gterm-control.sock"))?;
        let trace = Arc::new(Trace::default());
        let relay = tokio::spawn(serve_relay(
            listener,
            home.join("gterm-control.sock"),
            fault,
            trace.clone(),
        ));
        Ok(Self {
            home,
            trace,
            relay,
            _child: child,
        })
    }

    fn count(&self, method: &str) -> usize {
        self.trace
            .methods
            .lock()
            .expect("fixture method trace")
            .iter()
            .filter(|seen| seen.as_str() == method)
            .count()
    }
}

impl Drop for RealHost {
    fn drop(&mut self) {
        self.relay.abort();
    }
}

async fn serve_relay(listener: UnixListener, upstream: PathBuf, fault: Fault, trace: Arc<Trace>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            socket = listener.accept() => {
                let Ok((socket, _)) = socket else { return };
                connections.spawn(relay_connection(socket, upstream.clone(), fault, trace.clone()));
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn relay_connection(
    socket: UnixStream,
    upstream: PathBuf,
    fault: Fault,
    trace: Arc<Trace>,
) -> Result<()> {
    let mut upstream = BufReader::new(UnixStream::connect(upstream).await?);
    let mut downstream = BufReader::new(socket);
    let mut request_line = String::new();
    let mut reply_line = String::new();
    loop {
        request_line.clear();
        if downstream.read_line(&mut request_line).await? == 0 {
            return Ok(());
        }
        let mut request: Value = serde_json::from_str(&request_line)?;
        let method = request["method"]
            .as_str()
            .context("relay method")?
            .to_owned();
        trace
            .methods
            .lock()
            .expect("fixture method trace")
            .push(method.clone());
        if fault == Fault::RejectPrepare && method == "spawn" {
            request["rows"] = json!(0);
            request_line = format!("{request}\n");
        }
        upstream
            .get_mut()
            .write_all(request_line.as_bytes())
            .await?;
        reply_line.clear();
        if upstream.read_line(&mut reply_line).await? == 0 {
            return Ok(());
        }
        let mut reply: Value = serde_json::from_str(&reply_line)?;
        if method == "reserve_observer" && reply["ok"] == true {
            let mut first = trace.reservation.lock().expect("fixture reserved identity");
            if first.is_none() {
                *first = reply["reservation_id"].as_str().map(str::to_owned);
            }
        }
        if reply["ok"] == true && fault == Fault::DropReserveReply && method == "reserve_observer" {
            trace.faulted.notify_one();
            return Ok(());
        }
        if reply["ok"] == true && matches!(fault, Fault::DropPrepareReply(_)) && method == "spawn" {
            trace.prepare_reply_lost.store(true, Ordering::SeqCst);
            trace.faulted.notify_one();
            return Ok(());
        }
        if reply["ok"] == true
            && matches!(
                (fault, method.as_str()),
                (Fault::SilentReserve, "reserve_observer") | (Fault::SilentPrepare, "spawn")
            )
        {
            request_line.clear();
            anyhow::ensure!(downstream.read_line(&mut request_line).await? == 0);
            return Ok(());
        }
        if reply["ok"] == true && fault == Fault::CancelAfterPrepare && method == "spawn" {
            trace.faulted.notify_one();
            trace.resume.notified().await;
        }
        if let Fault::DropPrepareReply(Some(view)) = fault
            && trace.prepare_reply_lost.load(Ordering::SeqCst)
        {
            match (view, method.as_str()) {
                (RecoveryView::OtherEpoch, "hello") => {
                    reply["host_epoch"] = json!("replacement-fixture-epoch");
                }
                (RecoveryView::OtherEpoch, "list") => {
                    reply["epoch"] = json!("replacement-fixture-epoch");
                }
                (RecoveryView::Committed | RecoveryView::OtherReservation, "list") => {
                    if let Some(row) = reply["terminals"]
                        .as_array_mut()
                        .and_then(|rows| rows.first_mut())
                    {
                        match view {
                            RecoveryView::Committed => row["commit_state"] = json!("committed"),
                            RecoveryView::OtherReservation => {
                                row["reservation_id"] = json!("other-fixture-reservation")
                            }
                            RecoveryView::OtherEpoch => unreachable!("handled separately"),
                        }
                    }
                }
                _ => {}
            }
            reply_line = format!("{reply}\n");
        }
        downstream
            .get_mut()
            .write_all(reply_line.as_bytes())
            .await?;
    }
}

#[tokio::test]
async fn rejected_node_prepare_releases_reservation_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::RejectPrepare).await?;
    assert_eq!(failure.reason, ExitReason::LaunchFailed);
    assert!(failure.detail.contains("invalid_dimensions"), "{failure:?}");
    assert!(!failure.maybe_launched);
    Ok(())
}

#[tokio::test]
async fn cancelled_node_prepare_releases_reservation_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::CancelAfterPrepare).await?;
    assert_eq!(failure.reason, ExitReason::Cancelled);
    assert!(!failure.maybe_launched);
    Ok(())
}

#[tokio::test]
async fn lost_node_reserve_reply_releases_reservation_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::DropReserveReply).await?;
    assert_eq!(failure.reason, ExitReason::LaunchFailed);
    assert!(!failure.maybe_launched);
    Ok(())
}

#[tokio::test]
async fn lost_node_prepare_reply_retires_one_prepared_child_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::DropPrepareReply(None)).await?;
    assert_eq!(failure.reason, ExitReason::LaunchFailed);
    assert!(!failure.maybe_launched);
    Ok(())
}

#[tokio::test]
async fn silent_node_reserve_reply_reaches_the_deadline_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::SilentReserve).await?;
    assert_eq!(failure.reason, ExitReason::LaunchFailed);
    assert!(
        failure
            .detail
            .contains("node host control deadline exceeded")
    );
    assert!(!failure.maybe_launched);
    Ok(())
}

#[tokio::test]
async fn silent_node_prepare_reply_reaches_the_deadline_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::SilentPrepare).await?;
    assert_eq!(failure.reason, ExitReason::LaunchFailed);
    assert!(
        failure
            .detail
            .contains("node host control deadline exceeded")
    );
    assert!(!failure.maybe_launched);
    Ok(())
}

#[tokio::test]
async fn uncertain_prepare_leaves_replacement_epoch_untouched_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::DropPrepareReply(Some(RecoveryView::OtherEpoch))).await?;
    assert!(failure.maybe_launched);
    Ok(())
}

#[tokio::test]
async fn uncertain_prepare_leaves_committed_terminal_untouched_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::DropPrepareReply(Some(RecoveryView::Committed))).await?;
    assert!(failure.maybe_launched);
    Ok(())
}

#[tokio::test]
async fn uncertain_prepare_leaves_another_reservation_untouched_on_real_gterm() -> Result<()> {
    let failure = exercise(Fault::DropPrepareReply(Some(
        RecoveryView::OtherReservation,
    )))
    .await?;
    assert!(failure.maybe_launched);
    Ok(())
}

async fn exercise(fault: Fault) -> Result<LaunchFailure> {
    let fixture = LaunchFixture::build_case_with_host(false, "claude-fresh", |home| {
        RealHost::start(home, fault)
    })
    .await?;
    let marker = install_child_witness(&fixture)?;
    let cwd = fixture.tree.path("workspace");
    let launch = launch_with(
        &fixture.agents,
        &fixture.context,
        &fixture.payload.run_id,
        &fixture.payload,
        &cwd,
    );
    let failure = if fault == Fault::CancelAfterPrepare {
        tokio::pin!(launch);
        let observed = tokio::time::timeout(
            Duration::from_secs(8),
            fixture.host.trace.faulted.notified(),
        );
        tokio::select! {
            early = &mut launch => return Err(anyhow::anyhow!("launch ended before a prepared child could be cancelled: {early:?}")),
            reached = observed => reached.context("real host prepared the child")?,
        }
        {
            let mut state = fixture.agents.state.lock().await;
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
            state.cancelled.insert(
                fixture.payload.run_id.clone(),
                u64::try_from(now.as_millis())?,
            );
            state.commit(&fixture.agents.home, &fixture.agents.changed)?;
        }
        fixture.host.trace.resume.notify_one();
        launch.await
    } else {
        tokio::time::timeout(Duration::from_secs(8), launch)
            .await
            .context("node launch exceeded its fixture deadline")?
    }
    .expect_err("faulted launch must fail");

    assert_eq!(
        fixture.host.count("reserve_observer"),
        1,
        "{fault:?}: {failure:?}"
    );
    assert_eq!(
        fixture.host.count("spawn"),
        usize::from(!matches!(
            fault,
            Fault::DropReserveReply | Fault::SilentReserve
        ))
    );
    assert_eq!(fixture.host.count("spawn_commit"), 0);
    assert_eq!(
        fixture.host.count("kill"),
        usize::from(matches!(
            fault,
            Fault::CancelAfterPrepare | Fault::DropPrepareReply(None) | Fault::SilentPrepare
        )),
        "{fault:?}"
    );
    assert_eq!(
        fixture.host.count("release_observer"),
        usize::from(fault == Fault::RejectPrepare),
        "{fault:?}"
    );
    assert!(
        !marker.exists(),
        "{fault:?}: the provider started before commit"
    );
    let remains_uncertain = matches!(fault, Fault::DropPrepareReply(Some(_)));

    let reservation_id = fixture
        .host
        .trace
        .reservation
        .lock()
        .expect("fixture reserved identity")
        .clone()
        .context("real host granted a reservation")?;
    let control = HostControl::new(&fixture.host.home);
    if remains_uncertain {
        let mut client = control.connect().await?;
        let terminals = client.list().await?.terminals;
        let row = terminals
            .first()
            .context("fixture still has the prepared child")?;
        assert_eq!(row["reservation_id"], reservation_id);
        client
            .kill(
                row["host_terminal_id"]
                    .as_str()
                    .context("fixture host ID")?,
                0,
            )
            .await?;
        return Ok(failure);
    }
    // The probe uses a mismatched key. It cannot release any existing reservation,
    // so released=true proves the attempted reservation had already been removed.
    wait_until(Duration::from_secs(4), || async {
        let mut client = control.connect().await?;
        let reply = client
            .release_observer(&reservation_id, "probe-only-key")
            .await?;
        Ok(reply["released"] == true)
    })
    .await
    .with_context(|| format!("{fault:?}: reservation remained active"))?;
    let mut client = control.connect().await?;
    assert!(
        client.list().await?.terminals.is_empty(),
        "{fault:?}: a child is still listed"
    );
    let mut request = SpawnRequest {
        terminal_id: "after-fault".into(),
        spawn_key: "after-fault-attempt".into(),
        argv: vec!["/bin/sleep".into(), "12".into()],
        cwd: fixture.host.home.display().to_string(),
        env: Default::default(),
        clear_env: false,
        cols: 80,
        rows: 24,
        commit_deadline_ms: 10_000,
        reservation_id: None,
        reserve_key: Some("after-fault-reserve".into()),
    };
    let reserved = client
        .reserve_observer(&request.terminal_id, "after-fault-reserve")
        .await?;
    request.reservation_id = Some(
        reserved["reservation_id"]
            .as_str()
            .context("fresh reservation")?
            .into(),
    );
    let prepared = client.spawn(&request).await?;
    client
        .spawn_commit(&request.terminal_id, &request.spawn_key, None)
        .await?;
    client.kill(&prepared.host_terminal_id, 0).await?;
    Ok(failure)
}
