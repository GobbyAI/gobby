use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use gobby_core::mcp::{ToolContext, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::transcript_service::HubTranscriptsSource;
use gobby_test_support::signed_bash::{LaunchDir, launch_dir, link_signed_bash};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::super::{family_with_owner, target_gate::NativeTargetGate};
use super::{TERMINAL, WORKER_REPLY_BUDGET, with_bound_terminal};
use crate::lifecycle::worker_ops::WorkerOps;
use crate::lifecycle::worker_ops::tests::{Answer, Rig, rig};

const EPOCH: &str = "fixture-host-epoch";
pub(crate) const SLOT: &str = "fixture-host-terminal";
const TOKEN: &str = "terminal-tool-fixture-token";
const BIRTH: f64 = 123.0;

pub(crate) struct Host {
    _launch: LaunchDir,
    process: Child,
    task: JoinHandle<Result<()>>,
    pub(crate) effects: Arc<Mutex<Vec<Value>>>,
}

impl Host {
    pub(crate) fn start(home: &Path, pgid: u32) -> Result<Self> {
        let listener = UnixListener::bind(home.join("gterm-control.sock"))?;
        fs::write(home.join("gterm-control.token"), TOKEN)?;
        let launch = launch_dir()?;
        let binary = launch.path().join("gterm");
        link_signed_bash(&binary)?;
        let mut process = Command::new(binary)
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let pid = process.id();
        if let Err(error) = fs::write(home.join("gterm.pid"), pid.to_string()) {
            let _ = process.kill();
            let _ = process.wait();
            return Err(error.into());
        }
        let effects = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn(serve(listener, pid, pgid, Arc::clone(&effects)));
        Ok(Self {
            _launch: launch,
            process,
            task,
            effects,
        })
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

async fn serve(
    listener: UnixListener,
    pid: u32,
    pgid: u32,
    effects: Arc<Mutex<Vec<Value>>>,
) -> Result<()> {
    let mut inventory = vec![json!({
        "terminal_id": TERMINAL, "host_terminal_id": SLOT,
        "pgid": pgid, "start_time": BIRTH, "commit_state": "committed",
    })];
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        while reader.read_line(&mut line).await? != 0 {
            let request: Value = serde_json::from_str(&line)?;
            line.clear();
            let mut reply = match request["method"].as_str() {
                Some("hello") if request["control_token"] == TOKEN => json!({
                    "ok": true, "protocol_version": 1, "host_epoch": EPOCH,
                    "version": "fixture", "capabilities": [],
                }),
                Some("ping") => json!({
                    "ok": true, "host_epoch": EPOCH, "version": "fixture", "host_pid": pid,
                }),
                Some("list") => {
                    json!({"ok": true, "epoch": EPOCH, "seq": 0, "terminals": inventory})
                }
                Some("snapshot") if request["host_terminal_id"] == SLOT => {
                    effects
                        .lock()
                        .expect("host effect record")
                        .push(json!({"snapshot": request["max_lines"]}));
                    json!({"ok": true, "mode": "text", "text": "isolated host output",
                        "truncated": true, "dropped_bytes": 5, "total_bytes": 25})
                }
                Some("kill") if request["host_terminal_id"] == SLOT => {
                    effects
                        .lock()
                        .expect("host effect record")
                        .push(json!({"kill": SLOT}));
                    inventory.clear();
                    json!({"ok": true, "epoch": EPOCH, "seq": 0, "killed": true})
                }
                _ => json!({"ok": false, "error": "unexpected_fixture_request"}),
            };
            reply["id"] = request["id"].clone();
            let mut wire = serde_json::to_vec(&reply)?;
            wire.push(b'\n');
            reader.get_mut().write_all(&wire).await?;
        }
    }
}

/// The gate of a daemon that owns the host under `home`.
pub(crate) fn owner_gate(pool: Arc<Pool>, home: &Path) -> Result<Arc<NativeTargetGate>> {
    fs::write(home.join("machine_id"), super::MACHINE)?;
    let gate = NativeTargetGate::new(pool, Default::default());
    gate.set_home(home.to_owned());
    Ok(gate)
}

fn owner_registry(
    pool: Arc<Pool>,
    home: &Path,
    answers: impl IntoIterator<Item = Answer>,
) -> Result<(ToolRegistry, Rig)> {
    let script = rig(answers);
    let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
    let gate = owner_gate(Arc::clone(&pool), home)?;
    let transcripts: HubTranscriptsSource = Arc::new(|| None);
    let family = family_with_owner(pool, ops, transcripts, WORKER_REPLY_BUDGET, Some(gate));
    let registry = ToolRegistry::new(vec![family])?;
    Ok((registry, script))
}

pub(crate) fn dead_group() -> Result<u32> {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .process_group(0)
        .spawn()?;
    let pgid = child.id();
    ensure!(child.wait()?.success(), "fixture process group exits");
    Ok(pgid)
}

pub(crate) async fn record_group(pool: &Pool, pgid: u32) -> Result<()> {
    let process = json!({"pgid": pgid, "start_time": BIRTH}).to_string();
    pool.get()
        .await?
        .execute(
            "UPDATE terminals SET process = $1::text::jsonb WHERE id = $2::text::uuid",
            &[&process, &TERMINAL],
        )
        .await?;
    Ok(())
}

async fn terminate(registry: &ToolRegistry, context: ToolContext) -> Result<Value> {
    Ok(registry
        .call(
            "gobby-sessions",
            "terminate_terminal",
            context,
            json!({"reference": TERMINAL}),
        )
        .await?)
}

pub(crate) async fn terminal_state(pool: &Pool) -> Result<String> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT state FROM terminals WHERE id = $1::text::uuid",
            &[&TERMINAL],
        )
        .await?
        .get(0))
}

#[test]
fn owner_capture_uses_the_isolated_host_for_tail_and_full_output() -> Result<()> {
    with_bound_terminal(|pool, context| async move {
        let home = tempfile::tempdir_in("/tmp")?;
        let pgid = dead_group()?;
        record_group(&pool, pgid).await?;
        let host = Host::start(home.path(), pgid)?;
        let worker_capture = json!({
            "text": "worker fallback output", "truncated": false,
            "dropped_bytes": null, "total_bytes": null,
        });
        let (registry, script) = owner_registry(
            pool,
            home.path(),
            [
                Answer::Reply(worker_capture.clone()),
                Answer::Reply(worker_capture),
            ],
        )?;
        for lines in [6, 10_000] {
            let capture = registry
                .call(
                    "gobby-sessions",
                    "capture_output",
                    context.clone(),
                    json!({"session_id": super::TARGET, "lines": lines}),
                )
                .await?;
            assert_eq!(
                capture,
                json!({"success": true, "output": "isolated host output", "via": "native",
                    "truncated": true, "dropped_bytes": 5, "total_bytes": 25})
            );
        }
        assert!(script.worker.frames().is_empty());
        assert_eq!(
            *host.effects.lock().expect("host effect record"),
            [json!({"snapshot": 6}), json!({"snapshot": 10_000})]
        );
        Ok(())
    })
}

#[test]
fn owner_terminate_settles_only_after_the_host_confirms_absence() -> Result<()> {
    with_bound_terminal(|pool, mut context| async move {
        let home = tempfile::tempdir_in("/tmp")?;
        let pgid = dead_group()?;
        record_group(&pool, pgid).await?;
        let host = Host::start(home.path(), pgid)?;
        context.session_id = None;
        let (registry, script) = owner_registry(
            Arc::clone(&pool),
            home.path(),
            [Answer::Reply(json!({"killed": true, "error": null}))],
        )?;
        let result = terminate(&registry, context.clone()).await?;
        assert_eq!(result["state"], "exited", "{result}");
        assert_eq!(terminal_state(&pool).await?, "exited");
        assert_eq!(
            terminate(&registry, context).await?["error_code"],
            "not_live"
        );
        assert!(script.worker.frames().is_empty());
        assert_eq!(
            *host.effects.lock().expect("host effect record"),
            [json!({"kill": SLOT})]
        );
        Ok(())
    })
}

#[test]
fn owner_terminate_leaves_the_row_live_without_a_host_answer() -> Result<()> {
    with_bound_terminal(|pool, mut context| async move {
        let home = tempfile::tempdir_in("/tmp")?;
        record_group(&pool, dead_group()?).await?;
        context.session_id = None;
        let (registry, script) = owner_registry(
            Arc::clone(&pool),
            home.path(),
            [Answer::Reply(json!({"killed": true, "error": null}))],
        )?;
        let result = terminate(&registry, context).await?;
        assert_eq!(result["error_code"], "terminal_failed", "{result}");
        assert_eq!(terminal_state(&pool).await?, "live");
        assert!(script.worker.frames().is_empty());
        Ok(())
    })
}
