use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::Extensions;
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead, HostEvent, HostResume};
use gobby_terminals::control::PROTOCOL_VERSION;
use gobby_terminals::native_write::NativeWrite;
use gobby_terminals::repository::{Backend, Ownership, State, Terminal};
use gobby_terminals::write::{Delivery, Kind, Runtime, Stage, Step};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::*;
use crate::state_services::tests::terminal_process_with;

const EPOCH: &str = "fixture-epoch";
const BOUND: Duration = Duration::from_secs(5);

fn context() -> Result<FamilyContext> {
    let mut extensions = Extensions::new();
    extensions.insert(NativeComposerLedger::default());
    Ok(terminal_process_with(RouteBackend::Native, extensions)?.ctx)
}

fn options(home: &Path) -> HostOptions {
    HostOptions {
        gobby_home: Some(home.to_owned()),
        socket_dir: home.to_owned(),
        health_interval: Duration::from_secs(1),
        ..HostOptions::default()
    }
}

#[tokio::test]
async fn composer_owner_stop_withholds_old_delivery_proof() -> Result<()> {
    for drop_without_stop in [false, true] {
        let home = tempfile::tempdir()?;
        let ctx = context()?;
        let owner = ComposerOwner::start(&ctx, home.path(), &options(home.path())).await?;
        let slot = ctx.extension::<NativeComposerLedger>().unwrap();
        let mut ledger = slot.0.lock().await;
        ledger.record_spawn("fixture", "epoch");
        ledger.resume_host(HostResume {
            epoch: "epoch",
            seq: 0,
            since: Some(0),
            gap: false,
            composer_floor: Some(0),
            composer_gap: None,
        });
        assert_eq!(ledger.read_for_delivery("fixture"), ComposerRead::Empty);
        // Hold the ledger lock across synchronous Drop to exercise a reader
        // that was already using the shared ledger when the owner was closed.
        if drop_without_stop {
            drop(owner);
            assert_ne!(ledger.read_for_delivery("fixture"), ComposerRead::Empty);
        } else {
            drop(ledger);
            owner.stop().await;
            assert_ne!(
                slot.0.lock().await.read_for_delivery("fixture"),
                ComposerRead::Empty
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn composer_owner_refuses_until_a_retiring_generation_releases() -> Result<()> {
    let home = tempfile::tempdir()?;
    let ctx = context()?;
    let retired =
        ComposerSaver::acquire(home.path(), Arc::new(Mutex::new(ComposerLedger::default())))
            .await?;
    let options = options(home.path());
    let host = HostFixture::start(home.path())?;
    let abandoned = ComposerOwner::start(&ctx, home.path(), &options).await?;
    drop(abandoned);
    assert!(!ctx.degraded().contains("composer_ledger"));
    let successor = tokio::time::timeout(BOUND, ComposerOwner::start(&ctx, home.path(), &options))
        .await
        .expect("contended ownership must not block daemon startup")
        .expect("contended ownership leaves the daemon running");
    let writer = NativeWrite::new(options).with_composer_saver(Arc::clone(&successor.saver));
    let terminal = terminal();
    let input = Step {
        kind: Kind::Input,
        payload: "fixture input".into(),
        submit: false,
    };
    let refused = writer
        .write(&terminal, &input)
        .await
        .expect_err("lock held");
    assert_eq!(refused.stage, Stage::None);
    assert_eq!(refused.code, "composer_guard_unavailable");
    assert_eq!(host.writes.load(Ordering::SeqCst), 0);
    assert!(ctx.degraded().contains("composer_ledger"));
    let slot = ctx.extension::<NativeComposerLedger>().unwrap();
    let terminal_id = terminal.id.to_string();
    {
        let mut ledger = slot.0.lock().await;
        ledger.record_spawn(&terminal_id, EPOCH);
        assert_ne!(ledger.read_for_delivery(&terminal_id), ComposerRead::Empty);
    }

    // Publish the predecessor's last checkpoint while it still owns the path.
    let mut checkpoint = ComposerLedger::default();
    checkpoint.record_spawn(&terminal.id.to_string(), EPOCH);
    checkpoint.observe_host_event(EPOCH, 41, HostEvent::Control, None, 0.0);
    checkpoint.save(&home.path().join("runtime/composer_ledger.json"))?;
    retired.close();

    tokio::time::timeout(BOUND, async {
        loop {
            {
                let ledger = slot.0.lock().await;
                if ledger.host_cursor() == Some((EPOCH, 41))
                    && !ctx.degraded().contains("composer_ledger")
                {
                    assert_ne!(ledger.read_for_delivery(&terminal_id), ComposerRead::Empty);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the running successor loads the predecessor's last checkpoint");
    assert_eq!(
        writer.write(&terminal, &input).await,
        Ok(Delivery::Delivered)
    );
    assert_eq!(host.writes.load(Ordering::SeqCst), 1);
    successor.stop().await;
    Ok(())
}

fn terminal() -> Terminal {
    let now = chrono::Utc::now();
    Terminal {
        id: Uuid::new_v4(),
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Pending,
        spawn_key: None,
        machine_id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
        session_id: None,
        agent_run_id: None,
        locator: Some(json!({"host_terminal_id": "fixture-slot"})),
        locator_key: None,
        title: None,
        host_epoch: Some(EPOCH.into()),
        rows: None,
        cols: None,
        attempt_generation: 0,
        attempt_started_at: now,
        process: None,
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: None,
    }
}

struct HostFixture {
    _launch: gobby_test_support::signed_bash::LaunchDir,
    _process: tokio::process::Child,
    task: JoinHandle<Result<()>>,
    writes: Arc<AtomicUsize>,
}

impl HostFixture {
    fn start(home: &Path) -> Result<Self> {
        use gobby_test_support::signed_bash::{launch_dir, link_signed_bash};

        let launch = launch_dir()?;
        std::os::unix::fs::symlink(launch.path(), home.join("bin"))?;
        let binary = launch.path().join("gterm");
        link_signed_bash(&binary)?;
        let process = tokio::process::Command::new(binary)
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let pid = process.id().context("fixture host pid")?;
        std::fs::write(home.join("gterm.pid"), pid.to_string())?;
        std::fs::write(home.join("gterm-control.token"), "fixture-token")?;
        let listener = UnixListener::bind(home.join("gterm-control.sock"))?;
        let writes = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&writes);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            let mut ordinal = 0_u64;
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (stream, _) = accepted?;
                        ordinal += 1;
                        let connection = format!("fixture:{ordinal}");
                        let writes = Arc::clone(&recorded);
                        connections.spawn(serve_host(stream, connection, pid, writes));
                    }
                    Some(result) = connections.join_next(), if !connections.is_empty() => {
                        result??;
                    }
                }
            }
        });
        Ok(Self {
            _launch: launch,
            _process: process,
            task,
            writes,
        })
    }
}

impl Drop for HostFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_host(
    stream: tokio::net::UnixStream,
    connection: String,
    pid: u32,
    writes: Arc<AtomicUsize>,
) -> Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    while stream.read_line(&mut line).await? != 0 {
        let request: Value = serde_json::from_str(&line)?;
        let mut response = match request["method"].as_str() {
            Some("hello") if request["control_token"] == "fixture-token" => json!({
                "ok": true, "host_epoch": EPOCH, "version": "fixture",
                "protocol_version": PROTOCOL_VERSION, "connection_id": connection,
            }),
            Some("ping") => json!({
                "ok": true, "host_epoch": EPOCH, "version": "fixture", "host_pid": pid,
            }),
            Some("write") => {
                writes.fetch_add(1, Ordering::SeqCst);
                json!({"ok": true, "written": true})
            }
            Some("subscribe_events") => return Ok(()),
            method => anyhow::bail!("unexpected fixture host method {method:?}"),
        };
        response["id"] = request["id"].clone();
        stream
            .get_mut()
            .write_all(format!("{response}\n").as_bytes())
            .await?;
        line.clear();
    }
    Ok(())
}
