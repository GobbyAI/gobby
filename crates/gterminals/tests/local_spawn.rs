//! Launches on a scripted terminal host, against real terminal rows and a real write fence.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::Context as _;
use chrono::Utc;
use gobby_core::write_fence::WriteFence;
use gobby_terminals::{
    control::ControlClient,
    host::HostFailure,
    local_spawn::{Dial, LocalSpawn, LocalSpawner, SpawnOutcome, ThemeSource},
    repository::{State, Terminal},
    settler::Ready,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex},
    sync::{Semaphore, watch},
    time::timeout,
};
use uuid::Uuid;

use super::common::{Hub, terminal};

#[path = "local_spawn/composer.rs"]
mod composer;
#[cfg(unix)]
#[path = "local_spawn/real_host.rs"]
mod real_host;

const EPOCH: &str = "epoch-E";
const SLOT: &str = "slot-1";
const RESERVATION: &str = "rsv-1";
const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Script {
    epoch: String,
    /// Every request after the handshake, in the order the host received it.
    requests: Vec<Value>,
    /// The one slot, as `list` reports it.
    child: Option<Value>,
    /// The host refuses this method.
    refuses: Option<&'static str>,
    /// The host acts on this method once, then closes the connection without a reply.
    loses_reply_of: Option<&'static str>,
    /// The host closes the connection once, right after its reply to this method.
    hangs_up_after: Option<&'static str>,
    /// The host's epoch, and whether its child is gone, on every connection after a hang-up.
    after_hang_up: Option<(String, bool)>,
    /// The host waits for `gate` before it answers this method.
    holds_reply_of: Option<&'static str>,
}

/// A terminal host with one slot.
struct Host {
    script: Mutex<Script>,
    reached: Semaphore,
    gate: Semaphore,
}

impl Host {
    fn new(script: Script) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(Script {
                epoch: EPOCH.into(),
                ..script
            }),
            reached: Semaphore::new(0),
            gate: Semaphore::new(0),
        })
    }

    fn script(&self) -> MutexGuard<'_, Script> {
        self.script.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn methods(&self) -> Vec<String> {
        self.script()
            .requests
            .iter()
            .filter_map(|request| request["method"].as_str().map(str::to_owned))
            .collect()
    }

    fn count(&self, method: &str) -> usize {
        self.methods().iter().filter(|sent| *sent == method).count()
    }

    fn child_state(&self) -> Option<String> {
        let script = self.script();
        let child = script.child.as_ref()?;
        child["commit_state"].as_str().map(str::to_owned)
    }

    /// Waits until the host holds the reply it was told to hold.
    async fn held(&self) -> anyhow::Result<()> {
        timeout(PATIENCE, self.reached.acquire())
            .await
            .context("the host never received the request it holds")??
            .forget();
        Ok(())
    }

    fn act(&self, request: &Value) -> Value {
        let mut script = self.script();
        let method = request["method"].as_str().unwrap_or_default();
        script.requests.push(request.clone());
        if script.refuses == Some(method) {
            return json!({"ok": false, "error": "spawn_failed"});
        }
        match method {
            "reserve_observer" => json!({
                "ok": true, "reservation_id": RESERVATION,
                "reserve_key": request["reserve_key"], "reserve_generation": 1
            }),
            "spawn" => {
                let child = json!({
                    "terminal_id": request["terminal_id"], "spawn_key": request["spawn_key"],
                    "host_terminal_id": SLOT, "reservation_id": request["reservation_id"],
                    "reserve_generation": 1, "commit_state": "prepared",
                    "pgid": 4321, "start_time": 456.5
                });
                script.child = Some(child.clone());
                let mut reply = child;
                reply["ok"] = json!(true);
                reply
            }
            "spawn_commit" => match script.child.as_mut() {
                Some(child) => {
                    child["commit_state"] = json!("committed");
                    json!({"ok": true, "host_terminal_id": SLOT, "commit_state": "committed"})
                }
                None => json!({"ok": false, "error": "not_found"}),
            },
            "kill" => {
                let killed = script.child.take().is_some();
                json!({"ok": true, "killed": killed})
            }
            "list" => json!({
                "ok": true, "host_epoch": script.epoch, "epoch": script.epoch, "seq": 1,
                "terminals": script.child.iter().collect::<Vec<_>>()
            }),
            _ => json!({"ok": true, "released": true}),
        }
    }

    fn hang_up(&self) {
        let mut script = self.script();
        if let Some((epoch, gone)) = script.after_hang_up.take() {
            script.epoch = epoch;
            if gone {
                script.child = None;
            }
        }
    }

    async fn serve(self: Arc<Self>, stream: DuplexStream) -> anyhow::Result<()> {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        while stream.read_line(&mut line).await? > 0 {
            let request: Value = serde_json::from_str(&line)?;
            line.clear();
            let method = request["method"].as_str().unwrap_or_default();
            let mut reply = if method == "hello" {
                json!({
                    "ok": true, "host_epoch": self.script().epoch, "version": "1",
                    "protocol_version": 1, "connection_id": "c-1",
                    "capabilities": ["spawn_clear_env_v1"]
                })
            } else {
                self.act(&request)
            };
            let holds = self.script().holds_reply_of == Some(method);
            if holds {
                self.reached.add_permits(1);
                self.gate.acquire().await?.forget();
            }
            let loses = self.script().loses_reply_of.take_if(|lost| *lost == method);
            if loses.is_some() {
                self.hang_up();
                return Ok(());
            }
            let leaves = self.script().hangs_up_after.take_if(|last| *last == method);
            if leaves.is_some() {
                // The next connection sees the new state before this one is seen to end.
                self.hang_up();
            }
            reply["id"] = request["id"].clone();
            stream
                .get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await?;
            if leaves.is_some() {
                return Ok(());
            }
        }
        Ok(())
    }
}

struct Socket(Arc<Host>);

impl Dial for Socket {
    type Stream = DuplexStream;

    async fn open(&self) -> Result<ControlClient<DuplexStream>, HostFailure> {
        let (near, far) = duplex(64 * 1024);
        tokio::spawn(Arc::clone(&self.0).serve(far));
        let mut client = ControlClient::new(near);
        client
            .hello("token")
            .await
            .map_err(|error| HostFailure::PreAdoptionIo(error.to_string()))?;
        Ok(client)
    }
}

struct Case {
    hub: Hub,
    fence: WriteFence,
    host: Arc<Host>,
    ready: watch::Sender<Option<Ready>>,
    spawner: Arc<LocalSpawner<Socket>>,
    row: Terminal,
}

impl Case {
    async fn new(script: Script) -> anyhow::Result<Self> {
        let hub = Hub::new().await?;
        let (_, fence) = hub.recovery_pool(7).await?;
        let pool = hub.coordinator_pool()?;
        pool.rebind_fence(fence.clone());
        let mut row = terminal();
        row.attempt_started_at = Utc::now();
        row.process = None;
        hub.insert(&row).await?;
        let (ready, readiness) = watch::channel(Some(Ready {
            machine_id: row.machine_id,
            host_epoch: EPOCH.into(),
            fence: fence.clone(),
        }));
        let host = Host::new(script);
        let dial = Arc::new(Socket(Arc::clone(&host)));
        let spawner = Arc::new(LocalSpawner::new(pool, dial, readiness));
        Ok(Self {
            hub,
            fence,
            host,
            ready,
            spawner,
            row,
        })
    }

    fn request(&self) -> LocalSpawn {
        LocalSpawn {
            terminal_id: self.row.id,
            argv: vec!["/bin/sh".into()],
            cwd: "/".into(),
            env: BTreeMap::from([("NAME".into(), "value".into())]),
            clear_env: true,
            cols: 120,
            rows: 40,
            theme_from: None,
        }
    }

    async fn launch(&self) -> anyhow::Result<SpawnOutcome> {
        self.launch_request(self.request()).await
    }

    async fn launch_request(&self, request: LocalSpawn) -> anyhow::Result<SpawnOutcome> {
        timeout(PATIENCE, self.spawner.launch(request))
            .await
            .context("the launch did not end")
    }

    async fn stored(&self) -> anyhow::Result<Terminal> {
        self.hub.get(self.row.id).await
    }

    fn holds(&self) -> bool {
        self.spawner.launching().holds(self.row.id)
    }

    /// Waits until the launch no longer holds its row.
    async fn ended(&self) -> anyhow::Result<()> {
        timeout(PATIENCE, async {
            while self.holds() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("the launch still holds its row")
    }

    /// Starts a launch in a task and waits until the host holds its reply.
    async fn launch_until_held(&self) -> anyhow::Result<tokio::task::JoinHandle<SpawnOutcome>> {
        let (spawner, request) = (Arc::clone(&self.spawner), self.request());
        let task = tokio::spawn(async move { spawner.launch(request).await });
        self.host.held().await?;
        Ok(task)
    }
}

fn is_refused(outcome: &SpawnOutcome) -> bool {
    matches!(outcome, SpawnOutcome::Refused(_))
}

fn is_in_doubt(outcome: &SpawnOutcome) -> bool {
    matches!(outcome, SpawnOutcome::InDoubt(_))
}

#[tokio::test]
async fn a_launch_reserves_prepares_commits_and_goes_live() -> anyhow::Result<()> {
    let case = Case::new(Script::default()).await?;

    let outcome = case.launch().await?;

    assert_eq!(
        outcome,
        SpawnOutcome::Live {
            host_terminal_id: SLOT.into(),
            host_epoch: EPOCH.into(),
            pid: 4321
        }
    );
    assert_eq!(
        case.host.methods(),
        ["reserve_observer", "spawn", "spawn_commit"]
    );
    let spawn = case.host.script().requests[1].clone();
    assert_eq!(spawn["terminal_id"], json!(case.row.id.to_string()));
    assert_eq!(spawn["spawn_key"], json!(case.row.spawn_key));
    assert_eq!(spawn["reservation_id"], json!(RESERVATION));
    assert_eq!(spawn["argv"], json!(["/bin/sh"]));
    assert_eq!(
        spawn["env"],
        json!({"NAME": "value", "GOBBY_TERMINAL_ID": case.row.id.to_string()})
    );
    let row = case.stored().await?;
    assert_eq!(row.state, State::Live);
    assert_eq!(row.host_epoch.as_deref(), Some(EPOCH));
    assert_eq!(row.locator, Some(json!({"host_terminal_id": SLOT})));
    assert_eq!(
        row.locator_key.as_deref(),
        Some(format!("native:{EPOCH}:{SLOT}").as_str())
    );
    let process = row.process.context("the row names no process")?;
    assert_eq!(process["pgid"], json!(4321));
    assert!(!case.holds());
    Ok(())
}

#[tokio::test]
async fn a_launch_without_readiness_never_reaches_the_host() -> anyhow::Result<()> {
    let case = Case::new(Script::default()).await?;
    let ready = case.ready.borrow().clone();
    let foreign_machine = ready.clone().map(|ready| Ready {
        machine_id: Uuid::new_v4(),
        ..ready
    });
    let foreign_fence = ready.map(|ready| Ready {
        fence: WriteFence::new("another-deployment", 7),
        ..ready
    });

    for (name, found) in [
        ("no readiness", None),
        ("another machine", foreign_machine),
        ("another fence", foreign_fence),
    ] {
        case.ready.send_replace(found);
        let outcome = case.launch().await?;
        assert!(is_refused(&outcome), "{name}: {outcome:?}");
        assert!(case.host.methods().is_empty(), "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn a_replaced_daemon_never_reaches_the_host() -> anyhow::Result<()> {
    let case = Case::new(Script::default()).await?;
    case.hub.supersede(&case.fence).await?;

    let outcome = case.launch().await?;

    assert!(is_refused(&outcome), "{outcome:?}");
    assert!(case.host.methods().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_child_starts_on_its_spawners_colours_on_the_same_host_only() -> anyhow::Result<()> {
    let mut spawner = terminal();
    assert_eq!(ThemeSource::of(&spawner), None);
    spawner.host_epoch = Some(EPOCH.into());
    assert_eq!(ThemeSource::of(&spawner), None);
    spawner.locator = Some(json!({"host_terminal_id": "slot-0"}));
    let same_host = ThemeSource::of(&spawner).context("the spawner has a pane")?;
    let other_host = ThemeSource {
        host_epoch: "epoch-D".into(),
        ..same_host.clone()
    };

    for (source, sent) in [(same_host, json!("slot-0")), (other_host, Value::Null)] {
        let case = Case::new(Script::default()).await?;
        let request = LocalSpawn {
            theme_from: Some(source),
            ..case.request()
        };

        let outcome = case.launch_request(request).await?;

        assert!(
            matches!(outcome, SpawnOutcome::Live { .. }),
            "{sent}: {outcome:?}"
        );
        assert_eq!(case.host.script().requests[1]["theme_from"], sent);
    }
    Ok(())
}

#[tokio::test]
async fn a_host_of_another_epoch_gets_no_reservation() -> anyhow::Result<()> {
    let case = Case::new(Script::default()).await?;
    case.host.script().epoch = "epoch-F".into();

    let outcome = case.launch().await?;

    assert!(is_refused(&outcome), "{outcome:?}");
    assert!(case.host.methods().is_empty());
    assert_eq!(case.stored().await?.state, State::Exited);
    Ok(())
}

#[tokio::test]
async fn a_daemon_replaced_after_the_prepare_commits_nothing() -> anyhow::Result<()> {
    let case = Case::new(Script {
        holds_reply_of: Some("spawn"),
        ..Script::default()
    })
    .await?;
    let launch = case.launch_until_held().await?;
    case.hub.supersede(&case.fence).await?;
    case.host.gate.add_permits(1);

    let outcome = timeout(PATIENCE, launch).await??;

    assert!(!matches!(outcome, SpawnOutcome::Live { .. }), "{outcome:?}");
    assert_eq!(case.host.count("spawn_commit"), 0);
    assert_eq!(case.host.child_state(), None, "the prepared child ended");
    assert_eq!(case.stored().await?.state, State::Pending);
    assert!(!case.holds());
    Ok(())
}

#[tokio::test]
async fn a_successor_waits_until_the_commit_has_been_answered() -> anyhow::Result<()> {
    let case = Case::new(Script {
        holds_reply_of: Some("spawn_commit"),
        ..Script::default()
    })
    .await?;
    let launch = case.launch_until_held().await?;

    assert!(
        !case.hub.successor_may_start(&case.fence).await?,
        "the commit was sent without the write fence"
    );
    case.host.gate.add_permits(1);

    let outcome = timeout(PATIENCE, launch).await??;
    assert!(matches!(outcome, SpawnOutcome::Live { .. }), "{outcome:?}");
    assert!(case.hub.successor_may_start(&case.fence).await?);
    Ok(())
}

#[tokio::test]
async fn an_unsent_commit_is_sent_once_more_to_the_same_child() -> anyhow::Result<()> {
    let case = Case::new(Script {
        hangs_up_after: Some("spawn"),
        ..Script::default()
    })
    .await?;

    let outcome = case.launch().await?;

    assert!(matches!(outcome, SpawnOutcome::Live { .. }), "{outcome:?}");
    assert_eq!(case.host.count("spawn"), 1);
    assert_eq!(case.host.count("spawn_commit"), 1);
    assert_eq!(case.stored().await?.state, State::Live);
    Ok(())
}

#[tokio::test]
async fn an_unsent_commit_is_not_repeated_on_another_host_or_child() -> anyhow::Result<()> {
    for (name, after) in [
        ("another epoch", ("epoch-F".to_owned(), true)),
        ("the child is gone", (EPOCH.to_owned(), true)),
    ] {
        let case = Case::new(Script {
            hangs_up_after: Some("spawn"),
            after_hang_up: Some(after),
            ..Script::default()
        })
        .await?;

        let outcome = case.launch().await?;

        assert!(is_refused(&outcome), "{name}: {outcome:?}");
        assert_eq!(case.host.count("spawn_commit"), 0, "{name}");
        assert_eq!(case.host.count("spawn"), 1, "{name}");
        assert_eq!(case.stored().await?.state, State::Exited, "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn a_commit_without_an_answer_stays_in_doubt() -> anyhow::Result<()> {
    let case = Case::new(Script {
        loses_reply_of: Some("spawn_commit"),
        ..Script::default()
    })
    .await?;

    let outcome = case.launch().await?;

    assert!(is_in_doubt(&outcome), "{outcome:?}");
    assert_eq!(case.host.count("spawn_commit"), 1);
    assert_eq!(case.host.count("kill"), 0);
    assert_eq!(case.stored().await?.state, State::Pending);
    assert!(!case.holds(), "the settler may settle it");
    Ok(())
}

#[tokio::test]
async fn a_commit_whose_row_cannot_go_live_stays_in_doubt() -> anyhow::Result<()> {
    let case = Case::new(Script {
        holds_reply_of: Some("spawn_commit"),
        ..Script::default()
    })
    .await?;
    let launch = case.launch_until_held().await?;
    case.hub.fault(Some("commit")).await?;
    case.host.gate.add_permits(1);

    let outcome = timeout(PATIENCE, launch).await??;

    assert!(is_in_doubt(&outcome), "{outcome:?}");
    assert_eq!(case.host.count("kill"), 0);
    assert_eq!(case.host.child_state().as_deref(), Some("committed"));
    assert_eq!(case.stored().await?.state, State::Pending);
    assert!(!case.holds());
    Ok(())
}

#[tokio::test]
async fn a_refused_prepare_ends_the_row() -> anyhow::Result<()> {
    let case = Case::new(Script {
        refuses: Some("spawn"),
        ..Script::default()
    })
    .await?;

    let outcome = case.launch().await?;

    assert!(is_refused(&outcome), "{outcome:?}");
    assert_eq!(case.host.count("spawn_commit"), 0);
    assert_eq!(case.stored().await?.state, State::Exited);
    assert!(!case.holds());
    Ok(())
}

#[tokio::test]
async fn a_dropped_caller_leaves_no_prepared_child_and_no_hold() -> anyhow::Result<()> {
    let case = Case::new(Script {
        holds_reply_of: Some("spawn"),
        ..Script::default()
    })
    .await?;
    let launch = case.launch_until_held().await?;
    assert!(case.holds(), "a running launch holds its row");

    launch.abort();
    assert!(launch.await.is_err(), "the caller was dropped");
    assert!(case.holds(), "the launch outlives its caller");
    case.host.gate.add_permits(1);
    case.ended().await?;

    assert_eq!(case.host.count("spawn_commit"), 0);
    assert_eq!(case.host.child_state(), None);
    assert_eq!(case.stored().await?.state, State::Exited);
    // The write fence is free again once the launch has cleaned up.
    assert!(case.hub.successor_may_start(&case.fence).await?);
    Ok(())
}
