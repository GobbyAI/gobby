//! Isolated terminal-host protocol double; never contacts the installed host.
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::{Notify, broadcast},
    task::{JoinHandle, JoinSet},
};

pub const TOKEN: &str = "node-host-fixture-token";
pub const EPOCH: &str = "node-host-fixture-epoch";

pub struct FakeGterm {
    _launch: gobby_test_support::signed_bash::LaunchDir,
    script: Arc<Mutex<HostScript>>,
    writes: Arc<WriteGate>,
    process: Child,
    task: JoinHandle<()>,
    requests: Arc<RequestLog>,
    drop_next_list: Arc<AtomicBool>,
    reject_next_commit: Arc<AtomicBool>,
    lose_commit_reply: Arc<AtomicBool>,
    events: broadcast::Sender<Value>,
    exit_before_commit: Arc<AtomicBool>,
    disconnect_after_exit: Arc<AtomicBool>,
    resume_commit: Arc<Notify>,
    pause_list: Arc<AtomicBool>,
    list_snapshot: Arc<Notify>,
    subscription: Arc<Notify>,
    resume_list: Arc<Notify>,
    pause_snapshot: Arc<AtomicBool>,
    resume_snapshot: Arc<Notify>,
    spawn_reply: Arc<ReplyGate>,
    commit_reply: Arc<ReplyGate>,
}

#[derive(Default)]
struct WriteGate {
    pause: AtomicBool,
    disconnect: AtomicBool,
    received: Notify,
    release: Notify,
}

/// Every request the host received, with its receipt time, and a wake for each new one.
#[derive(Default)]
struct RequestLog {
    entries: Mutex<Vec<(Value, tokio::time::Instant)>>,
    recorded: Notify,
}

impl RequestLog {
    fn record(&self, request: Value) {
        self.entries
            .lock()
            .expect("fixture requests")
            .push((request, tokio::time::Instant::now()));
        self.recorded.notify_waiters();
    }

    fn count(&self, method: &str) -> usize {
        self.entries
            .lock()
            .expect("fixture requests")
            .iter()
            .filter(|(request, _)| request["method"] == method)
            .count()
    }
}

/// Holds one reply after the host has acted on its request.
#[derive(Default)]
struct ReplyGate {
    pause: AtomicBool,
    held: Notify,
    release: Notify,
}

impl FakeGterm {
    pub async fn start(home: &Path) -> Result<Self> {
        Self::start_with_inventory(home, Vec::new()).await
    }

    pub async fn start_with_inventory(home: &Path, inventory: Vec<Value>) -> Result<Self> {
        // The executable lives in a kept launch directory, which `home/bin` names, so a
        // late Gatekeeper scan finds it after the caller removes `home`.
        let launch = gobby_test_support::signed_bash::launch_dir()?;
        std::os::unix::fs::symlink(launch.path(), home.join("bin"))?;
        let binary = launch.path().join("gterm");
        // A shell builtin blocks without spawning another process; the held stdin keeps it.
        gobby_test_support::signed_bash::link_signed_bash(&binary)?;
        let mut process = Command::new(&binary)
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .spawn()?;
        let setup = (|| -> Result<UnixListener> {
            std::fs::write(home.join("gterm.pid"), process.id().to_string())?;
            std::fs::write(home.join("gterm-control.token"), format!("{TOKEN}\n"))?;
            Ok(UnixListener::bind(home.join("gterm-control.sock"))?)
        })();
        let listener = match setup {
            Ok(listener) => listener,
            Err(error) => {
                let _ = process.kill();
                let _ = process.wait();
                return Err(error);
            }
        };
        let requests = Arc::new(RequestLog::default());
        let writes = Arc::new(WriteGate::default());
        let drop_next_list = Arc::new(AtomicBool::new(false));
        let reject_next_commit = Arc::new(AtomicBool::new(false));
        let lose_commit_reply = Arc::new(AtomicBool::new(false));
        let (events, _) = broadcast::channel(16);
        let exit_before_commit = Arc::new(AtomicBool::new(false));
        let disconnect_after_exit = Arc::new(AtomicBool::new(false));
        let resume_commit = Arc::new(Notify::new());
        let pause_list = Arc::new(AtomicBool::new(false));
        let list_snapshot = Arc::new(Notify::new());
        let subscription = Arc::new(Notify::new());
        let resume_list = Arc::new(Notify::new());
        let pause_snapshot = Arc::new(AtomicBool::new(false));
        let resume_snapshot = Arc::new(Notify::new());
        let spawn_reply = Arc::new(ReplyGate::default());
        let commit_reply = Arc::new(ReplyGate::default());
        let script = Arc::new(Mutex::new(HostScript {
            inventory,
            pending: BTreeMap::new(),
            seq: 0,
            generation: 0,
            kill_outcome: KillOutcome::Stopped,
            pane: String::new(),
            refuse_write: false,
            refuse_snapshot: false,
        }));
        let task = tokio::spawn({
            let script = script.clone();
            let writes = writes.clone();
            let requests = requests.clone();
            let drop_next_list = drop_next_list.clone();
            let reject_next_commit = reject_next_commit.clone();
            let lose_commit_reply = lose_commit_reply.clone();
            let events = events.clone();
            let exit_before_commit = exit_before_commit.clone();
            let disconnect_after_exit = disconnect_after_exit.clone();
            let resume_commit = resume_commit.clone();
            let pause_list = pause_list.clone();
            let list_snapshot = list_snapshot.clone();
            let subscription = subscription.clone();
            let resume_list = resume_list.clone();
            let pause_snapshot = pause_snapshot.clone();
            let resume_snapshot = resume_snapshot.clone();
            let spawn_reply = spawn_reply.clone();
            let commit_reply = commit_reply.clone();
            let pid = process.id();
            async move {
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let Ok((stream, _)) = accepted else { return };
                            let requests = requests.clone();
                            let writes = writes.clone();
                            let drop_next_list = drop_next_list.clone();
                            let reject_next_commit = reject_next_commit.clone();
                            let lose_commit_reply = lose_commit_reply.clone();
                            let emit_events = events.clone();
                            let mut events = events.subscribe();
                            let exit_before_commit = exit_before_commit.clone();
                            let disconnect_after_exit = disconnect_after_exit.clone();
                            let resume_commit = resume_commit.clone();
                            let pause_list = pause_list.clone();
                            let list_snapshot = list_snapshot.clone();
                            let subscription = subscription.clone();
                            let resume_list = resume_list.clone();
                            let pause_snapshot = pause_snapshot.clone();
                            let resume_snapshot = resume_snapshot.clone();
                            let spawn_reply = spawn_reply.clone();
                            let commit_reply = commit_reply.clone();
                            let script = script.clone();
                            connections.spawn(async move {
                                let (reader, mut writer) = stream.into_split();
                                let mut reader = BufReader::new(reader);
                                let mut authenticated = false;
                                let mut subscribed = false;
                                let mut reservations = BTreeMap::new();
                                let mut line = String::new();
                                loop {
                                    line.clear();
                                    let request = tokio::select! {
                                        read = reader.read_line(&mut line) => {
                                            if !matches!(read, Ok(n) if n > 0) { return }
                                            let Ok(request) = serde_json::from_str::<Value>(&line) else { return };
                                            request
                                        }
                                        event = events.recv(), if subscribed => {
                                            let Ok(event) = event else { return };
                                            if send(&mut writer, &event).await.is_err() { return }
                                            if event["event"] == "terminal_exited"
                                                && disconnect_after_exit.swap(false, Ordering::SeqCst)
                                            { return }
                                            continue;
                                        }
                                    };
                                    requests.record(request.clone());
                                    let method = request["method"].as_str().unwrap_or("");
                                    if method == "write" {
                                        if writes.pause.swap(false, Ordering::SeqCst) {
                                            writes.received.notify_one();
                                            writes.release.notified().await;
                                        }
                                        if writes.disconnect.swap(false, Ordering::SeqCst) {
                                            return;
                                        }
                                    }
                                    if method == "list" && drop_next_list.swap(false, Ordering::SeqCst) { return }
                                    let mut reply = if method == "hello" {
                                        authenticated = request["control_token"] == TOKEN;
                                        if authenticated {
                                            json!({"ok":true,"protocol_version":1,"host_epoch":EPOCH,
                                                "version":"fixture","capabilities":[]})
                                        } else { json!({"ok":false,"error":"token_mismatch"}) }
                                    } else if !authenticated {
                                        json!({"ok":false,"error":"authentication_failure"})
                                    } else if method == "spawn_commit" && reject_next_commit.swap(false, Ordering::SeqCst) {
                                        json!({"ok":false,"error":"spawn_key_mismatch"})
                                    } else {
                                        if method == "subscribe_events" {
                                            subscribed = true;
                                            subscription.notify_one();
                                        }
                                        script.lock().expect("fixture inventory").reply(&request, pid, &mut reservations)
                                    };
                                    if method == "list" && pause_list.swap(false, Ordering::SeqCst) {
                                        list_snapshot.notify_one();
                                        resume_list.notified().await;
                                    }
                                    if method == "snapshot" && pause_snapshot.swap(false, Ordering::SeqCst) {
                                        resume_snapshot.notified().await;
                                    }
                                    // Keep the event cursor contiguous with this fixture's
                                    // spawn/commit sequence increments before emitting the exit.
                                    if matches!(method, "spawn" | "spawn_commit")
                                        && exit_before_commit.load(Ordering::SeqCst)
                                    {
                                        let _ = emit_events.send(json!({"event":"input_activity",
                                            "epoch":EPOCH,"seq":reply["seq"],
                                            "terminal_id":request["terminal_id"],
                                            "host_terminal_id":format!("host-{}", request["terminal_id"].as_str().unwrap()),
                                            "attachment_id":"fixture-input","kind":"input",
                                            "bytes":1,"submit":false}));
                                    }
                                    if method == "spawn_commit" && reply["ok"] == true
                                        && exit_before_commit.swap(false, Ordering::SeqCst)
                                    {
                                        let event = {
                                            let mut script = script.lock().expect("fixture inventory");
                                            script.inventory.retain(|item| item["terminal_id"] != request["terminal_id"]);
                                            script.seq += 1;
                                            json!({"event":"terminal_exited","epoch":EPOCH,"seq":script.seq,
                                                "terminal_id":request["terminal_id"],
                                                "host_terminal_id":format!("host-{}", request["terminal_id"].as_str().unwrap()),
                                                "exit_code":7})
                                        };
                                        let _ = emit_events.send(event);
                                        resume_commit.notified().await;
                                    }
                                    let gate = match method {
                                        "spawn" => Some(&spawn_reply),
                                        "spawn_commit" => Some(&commit_reply),
                                        _ => None,
                                    };
                                    if let Some(gate) = gate
                                        && gate.pause.swap(false, Ordering::SeqCst)
                                    {
                                        gate.held.notify_one();
                                        gate.release.notified().await;
                                    }
                                    if method == "spawn_commit" && lose_commit_reply.swap(false, Ordering::SeqCst) {
                                        reject_next_commit.store(true, Ordering::SeqCst);
                                        return;
                                    }
                                    reply["id"] = request["id"].clone();
                                    if send(&mut writer, &reply).await.is_err() { return }
                                }
                            });
                        }
                        _ = connections.join_next(), if !connections.is_empty() => {}
                    }
                }
            }
        });
        Ok(Self {
            _launch: launch,
            script,
            writes,
            process,
            task,
            requests,
            drop_next_list,
            reject_next_commit,
            lose_commit_reply,
            events,
            exit_before_commit,
            disconnect_after_exit,
            resume_commit,
            pause_list,
            list_snapshot,
            subscription,
            resume_list,
            pause_snapshot,
            resume_snapshot,
            spawn_reply,
            commit_reply,
        })
    }

    /// Holds the next `spawn` or `spawn_commit` reply after the host has acted on it.
    pub fn hold_next_reply(&self, method: &str) {
        self.reply_gate(method).pause.store(true, Ordering::SeqCst);
    }

    pub async fn wait_for_held_reply(&self, method: &str) {
        self.reply_gate(method).held.notified().await;
    }

    pub fn release_held_reply(&self, method: &str) {
        self.reply_gate(method).release.notify_one();
    }

    fn reply_gate(&self, method: &str) -> &ReplyGate {
        match method {
            "spawn" => &self.spawn_reply,
            "spawn_commit" => &self.commit_reply,
            other => panic!("the fixture host holds no `{other}` reply"),
        }
    }

    pub fn pause_next_list_reply(&self) {
        self.pause_list.store(true, Ordering::SeqCst);
    }

    pub async fn wait_for_list_snapshot(&self) {
        self.list_snapshot.notified().await;
    }

    /// Resolves once the host has accepted a `subscribe_events` request.
    pub async fn wait_for_subscription(&self) {
        self.subscription.notified().await;
    }

    pub fn release_list_reply(&self) {
        self.resume_list.notify_one();
    }

    /// Holds the next `snapshot` reply after the host has built it, so a test sets the pane first.
    pub fn pause_next_snapshot_reply(&self) {
        self.pause_snapshot.store(true, Ordering::SeqCst);
    }

    pub fn release_snapshot_reply(&self) {
        self.resume_snapshot.notify_one();
    }

    /// Resolves once the host has received at least `count` requests of `method`.
    pub async fn wait_for_requests(&self, method: &str, count: usize) {
        loop {
            // Register for the wake before counting, so a request recorded between
            // the count and the await still wakes this waiter.
            let recorded = self.requests.recorded.notified();
            tokio::pin!(recorded);
            recorded.as_mut().enable();
            if self.requests.count(method) >= count {
                return;
            }
            recorded.await;
        }
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests
            .entries
            .lock()
            .expect("fixture requests")
            .iter()
            .map(|(request, _)| request.clone())
            .collect()
    }

    /// Receipt times of one method's requests on the paused test clock, in arrival order.
    pub fn request_times(&self, method: &str) -> Vec<tokio::time::Instant> {
        self.requests
            .entries
            .lock()
            .expect("fixture requests")
            .iter()
            .filter(|(request, _)| request["method"] == method)
            .map(|(_, at)| *at)
            .collect()
    }

    pub fn set_pane(&self, text: &str) {
        self.script.lock().expect("fixture script").pane = text.into();
    }

    pub fn clear_inventory(&self) {
        self.script
            .lock()
            .expect("fixture script")
            .inventory
            .clear();
    }

    pub fn set_inventory(&self, terminals: Vec<Value>) {
        self.script.lock().expect("fixture script").inventory = terminals;
    }

    pub fn advance_generation(&self) {
        self.script.lock().expect("fixture script").generation += 1;
    }

    pub fn set_kill_outcome(&self, outcome: KillOutcome) {
        self.script.lock().expect("fixture script").kill_outcome = outcome;
    }

    pub fn refuse_writes(&self) {
        self.script.lock().expect("fixture script").refuse_write = true;
    }

    pub fn refuse_snapshots(&self) {
        self.script.lock().expect("fixture script").refuse_snapshot = true;
    }

    pub fn pause_next_write(&self) {
        self.writes.pause.store(true, Ordering::SeqCst);
    }

    pub async fn wait_for_write(&self) {
        self.writes.received.notified().await;
    }

    pub fn release_write(&self) {
        self.writes.release.notify_one();
    }

    pub fn disconnect_next_write(&self) {
        self.writes.disconnect.store(true, Ordering::SeqCst);
    }

    pub fn drop_next_list(&self) {
        self.drop_next_list.store(true, Ordering::SeqCst);
    }

    pub fn reject_next_commit(&self) {
        self.reject_next_commit.store(true, Ordering::SeqCst);
    }

    /// The next commit runs, but its reply is lost. The client's retry is then refused.
    pub fn lose_next_commit_reply(&self) {
        self.lose_commit_reply.store(true, Ordering::SeqCst);
    }

    pub fn terminal_exited(&self) -> Result<()> {
        self.events.send(json!({"event":"terminal_exited","epoch":EPOCH,"seq":1,
            "terminal_id":"fixture-terminal","host_terminal_id":"fixture-host-terminal","exit_code":0}))?;
        Ok(())
    }

    pub fn terminal_exited_for(&self, terminal_id: &str, host_terminal_id: &str) -> Result<()> {
        let seq = {
            let mut script = self.script.lock().expect("fixture inventory");
            script.seq += 1;
            script.seq
        };
        self.events
            .send(json!({"event":"terminal_exited","epoch":EPOCH,"seq":seq,
            "terminal_id":terminal_id,"host_terminal_id":host_terminal_id,"exit_code":0}))?;
        Ok(())
    }

    /// Hold the commit reply until the test observes the exit watcher's reconnect.
    pub fn exit_before_next_commit_reply(&self) {
        self.exit_before_commit.store(true, Ordering::SeqCst);
        self.disconnect_after_exit.store(true, Ordering::SeqCst);
    }

    pub fn release_commit_reply(&self) {
        self.resume_commit.notify_one();
    }

    pub fn alive(&mut self) -> Result<bool> {
        Ok(self.process.try_wait()?.is_none())
    }
}

pub enum KillOutcome {
    Stopped,
    StillListed,
    AbsentWithoutProof,
}

struct HostScript {
    pane: String,
    refuse_write: bool,
    refuse_snapshot: bool,
    inventory: Vec<Value>,
    pending: BTreeMap<String, Value>,
    seq: u64,
    generation: u64,
    kill_outcome: KillOutcome,
}

impl HostScript {
    fn reply(
        &mut self,
        request: &Value,
        pid: u32,
        reservations: &mut BTreeMap<String, (String, String)>,
    ) -> Value {
        match request["method"].as_str().unwrap_or("") {
            "ping" => json!({"ok":true,"host_epoch":EPOCH,"version":"fixture","host_pid":pid,
                "generation":self.generation}),
            "list" => json!({"ok":true,"epoch":EPOCH,"seq":self.seq,"terminals":self.inventory}),
            "subscribe_events" => json!({"ok":true,"epoch":EPOCH,"seq":self.seq,"gap":false}),
            "reserve_observer" => {
                let (Some(terminal_id), Some(key)) = (
                    nonempty(&request["terminal_id"]),
                    nonempty(&request["reserve_key"]),
                ) else {
                    return json!({"ok":false,"error":"invalid_request"});
                };
                let id = reservations
                    .iter()
                    .find(|(_, (terminal, reserve_key))| {
                        terminal == terminal_id && reserve_key == key
                    })
                    .map(|(id, _)| id.clone())
                    .unwrap_or_else(|| {
                        let id = format!("fixture-{}", uuid::Uuid::new_v4());
                        reservations.insert(id.clone(), (terminal_id.into(), key.into()));
                        id
                    });
                json!({"ok":true,"reservation_id":id,"reserve_key":key,"reserve_generation":1})
            }
            "release_observer" => {
                let id = request["reservation_id"].as_str().unwrap_or_default();
                if let Some((_, key)) = reservations.get(id)
                    && request["reserve_key"].as_str() != Some(key.as_str())
                {
                    return json!({"ok":false,"error":"invalid_reservation"});
                }
                reservations.remove(id);
                json!({"ok":true,"released":true})
            }
            "spawn" => {
                let id = request["reservation_id"].as_str().unwrap_or_default();
                let Some((terminal_id, key)) = reservations.get(id) else {
                    return json!({"ok":false,"error":"invalid_reservation"});
                };
                if request["terminal_id"].as_str() != Some(terminal_id.as_str())
                    || request["reserve_key"].as_str() != Some(key.as_str())
                {
                    return json!({"ok":false,"error":"invalid_reservation"});
                }
                let (terminal_id, _) = reservations.remove(id).expect("matched reservation");
                let prepared = json!({"terminal_id":terminal_id,
                    "host_terminal_id":format!("host-{terminal_id}"), "spawn_key":request["spawn_key"],
                    "pgid":pid, "start_time":1.0,"reservation_id":id,"reserve_generation":1});
                self.pending.insert(terminal_id, prepared.clone());
                self.seq += 1;
                let mut reply = prepared;
                reply["ok"] = json!(true);
                reply["epoch"] = json!(EPOCH);
                reply["seq"] = json!(self.seq);
                reply
            }
            "spawn_commit" => {
                let id = request["terminal_id"].as_str().unwrap_or("invalid");
                match self.pending.get(id) {
                    Some(prepared) if prepared["spawn_key"] == request["spawn_key"] => {
                        self.inventory
                            .push(self.pending.remove(id).expect("prepared entry"));
                        self.ack()
                    }
                    _ => json!({"ok":false,"error":"spawn_key_mismatch"}),
                }
            }
            "kill" => {
                let killed = match self.kill_outcome {
                    KillOutcome::StillListed => true,
                    KillOutcome::Stopped | KillOutcome::AbsentWithoutProof => {
                        let before = self.inventory.len() + self.pending.len();
                        self.inventory
                            .retain(|item| item["host_terminal_id"] != request["host_terminal_id"]);
                        self.pending.retain(|_, item| {
                            item["host_terminal_id"] != request["host_terminal_id"]
                        });
                        matches!(self.kill_outcome, KillOutcome::Stopped)
                            && self.inventory.len() + self.pending.len() < before
                    }
                };
                let mut reply = self.ack();
                reply["killed"] = json!(killed);
                reply
            }
            "snapshot" if self.refuse_snapshot => json!({"ok":false,"error":"snapshot_refused"}),
            "snapshot" => json!({"ok":true,"mode":"text","text":self.pane,
                "truncated":false,"dropped_bytes":0,"total_bytes":self.pane.len()}),
            "write" if self.refuse_write => json!({"ok":false,"error":"write_refused"}),
            "write" => self.ack(),
            _ => json!({"ok":false,"error":"unknown_method"}),
        }
    }

    fn ack(&mut self) -> Value {
        self.seq += 1;
        json!({"ok":true,"epoch":EPOCH,"seq":self.seq})
    }
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, reply: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(reply)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    Ok(())
}

impl Drop for FakeGterm {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
