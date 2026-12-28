use std::os::unix::net::UnixStream;

use gobby_core::comms_mirror_read::{CommsMirrorRead, Read, TranscriptDelivery, Unbound};
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_sessions::hook_rows::HookRows;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

mod owner;
mod speech;
use owner::LiveOwner;

use crate::front_door::hook_execution::lanes::effects;
use crate::hook_handlers::agent::AgentHostEffects;
use crate::hook_handlers::composer::agent_ports::{NativeAgent, NativeAgentHost};
use crate::hook_handlers::session_start::materialize::LifecycleRow;
use crate::hook_handlers::session_start::response::{StartEffect, native::SessionStartRuntime};
use crate::hook_handlers::stop;
use crate::lifecycle::worker_channel::{attach, read_frame};
use crate::lifecycle::worker_exchange::ExchangeDriver;
use crate::lifecycle::worker_handshake::WorkerSession;
use crate::lifecycle::worker_ops::{StopFlag, WorkerOpClient};

use super::*;

const ANSWER: &str = "Unpolled final assistant text.";

struct Frames(mpsc::UnboundedSender<Value>);

impl FramePublisher for Frames {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        if filter["type"] == "session_message" && filter["session_id"] == SESSION.to_string() {
            let frame = serde_json::from_str(&frames[0]).expect("a rendered transcript frame");
            let _ = self.0.send(frame);
        }
        Ok(())
    }
}

fn processor_operation_result(op: &str) -> Option<Value> {
    match op {
        "communications.transcript_mirror_start_offset" => Some(json!(0)),
        "communications.get_transcript_delivery" => Some(json!(false)),
        "communications.retry_transcript_deliveries"
        | "communications.hold_transcript_message"
        | "communications.mirror_session_message" => Some(Value::Null),
        _ => None,
    }
}

async fn answer_worker(
    mut socket: tokio::net::UnixStream,
    requests: mpsc::UnboundedSender<Value>,
) -> anyhow::Result<()> {
    loop {
        let bytes = read_frame(&mut socket, 1 << 20)
            .await
            .map_err(|_| anyhow::anyhow!("read worker request"))?;
        let frame: Value = serde_json::from_slice(&bytes)?;
        let body = &frame["body"];
        let _ = requests.send(body.clone());
        let op = body["op"].as_str().context("worker operation name")?;
        let result = processor_operation_result(op)
            .with_context(|| format!("unexpected worker operation: {op:?}"))?;
        let reply = serde_json::to_vec(&json!({
            "protocol_version": frame["protocol_version"],
            "generation": frame["generation"],
            "operation_id": frame["operation_id"],
            "result": result,
        }))?;
        socket.write_u32(u32::try_from(reply.len())?).await?;
        socket.write_all(&reply).await?;
    }
}

struct MirrorFixture {
    lanes: Lanes,
    fixture: Fixture,
    frames: mpsc::UnboundedReceiver<Value>,
    requests: mpsc::UnboundedReceiver<Value>,
    worker: tokio::task::JoinHandle<anyhow::Result<()>>,
    reads: mpsc::UnboundedReceiver<(String, bool)>,
    owner: Option<LiveOwner>,
}

struct UnusedModels;

impl SessionStartRuntime for UnusedModels {
    fn schedule_compact_continuation<'a>(&'a self, _: &'a LifecycleRow) -> StartEffect<'a> {
        panic!("completion cannot schedule a compact continuation")
    }

    fn resolve_model<'a>(&'a self, _: SessionSource, _: &'a str) -> BoxFut<'a, Option<String>> {
        panic!("completion cannot resolve a model")
    }
}

impl MirrorFixture {
    async fn new(
        mut fixture: Fixture,
        owner: Option<LiveOwner>,
        read_error: bool,
        release: Option<oneshot::Receiver<()>>,
    ) -> anyhow::Result<Self> {
        let session = WorkerSession::new(1).map_err(|_| anyhow::anyhow!("worker generation"))?;
        let spawn = attach(session)?;
        let channel = spawn
            .child_fds
            .into_iter()
            .next()
            .context("worker socket")?;
        let socket = UnixStream::from(channel);
        socket.set_nonblocking(true)?;
        let (requests_tx, mut requests) = mpsc::unbounded_channel();
        let socket = tokio::net::UnixStream::from_std(socket)?;
        let (retire, _) = mpsc::unbounded_channel();
        let (driver, client) = ExchangeDriver::spawn(
            spawn.attachment.link,
            spawn.attachment.session,
            retire.clone(),
        );
        let ops = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
        // Keep the exchange driver alive for the lifetime of the simulated worker.
        let worker = tokio::spawn(async move {
            let _driver = driver;
            answer_worker(socket, requests_tx).await
        });
        fixture.handles.worker_ops = Arc::new(WorkerOps::new(watch::channel(Some(ops)).1));
        let (frames_tx, frames) = mpsc::unbounded_channel();
        fixture.handles.publisher = Arc::new(Frames(frames_tx));
        let (reads_tx, reads) = mpsc::unbounded_channel();
        fixture.handles.comms_mirror_read = owner.as_ref().map(|owner| {
            Arc::new(Probe {
                owner: owner.activation.mirror_read(),
                reads: reads_tx,
                release: Mutex::new(release),
                read_error,
            }) as Arc<dyn CommsMirrorRead>
        });
        let overrides = Arc::new(Overrides(Arc::clone(&fixture.recorder)));
        let lanes = Lanes::build(fixture.handles.clone(), Some(overrides));
        let processor = lanes.processor().context("native transcript processor")?;
        std::fs::write(&fixture.transcript, "")?;
        processor
            .register(SESSION, &fixture.transcript, "claude")
            .await
            .map_err(|error| anyhow::anyhow!("register transcript: {error:?}"))?;
        while let Ok(request) = requests.try_recv() {
            assert_eq!(
                request["op"],
                "communications.transcript_mirror_start_offset"
            );
        }
        let record = json!({
            "type": "assistant",
            "timestamp": "2026-01-02T03:04:05Z",
            "message": {
                "id": "assistant-final",
                "role": "assistant",
                "content": [{"type": "text", "text": ANSWER}],
            },
        });
        std::fs::write(&fixture.transcript, format!("{record}\n"))?;
        Ok(Self {
            lanes,
            fixture,
            frames,
            requests,
            worker,
            reads,
            owner,
        })
    }

    async fn stop(&self, disposition: TurnDisposition, subagent: bool) -> anyhow::Result<()> {
        let runtime = self.lanes.stop_runtime().context("native STOP runtime")?;
        let rows = HookRows::new(self.fixture.pool(), &runtime.status, None, HUB);
        let row = rows
            .get(SESSION)
            .await
            .map_err(|error| anyhow::anyhow!("read STOP session: {error:?}"))?
            .context("admitted STOP session")?;
        let ports = self
            .lanes
            .native_stop(Some(&row), false)
            .context("native STOP ports")?;
        let mut event = stop_event();
        event.lifecycle.turn_disposition = disposition;
        event
            .data
            .insert("last_assistant_message".into(), json!(ANSWER));
        if subagent {
            event
                .metadata
                .insert("_native_subagent_binding".into(), Value::Bool(true));
        }
        stop::stop(&mut event, &ports)
            .await
            .map_err(|error| anyhow::anyhow!("native STOP response: {error:?}"))?;
        Ok(())
    }

    async fn after_agent_completion(&self) -> anyhow::Result<()> {
        let runtime = self.lanes.stop_runtime().context("native STOP runtime")?;
        let pool = self.fixture.pool();
        let rows = HookRows::new(pool, &runtime.status, None, HUB);
        let row = rows
            .get(SESSION)
            .await
            .map_err(|error| anyhow::anyhow!("read AfterAgent session: {error:?}"))?
            .context("admitted AfterAgent session")?;
        let stop = self
            .lanes
            .native_stop(Some(&row), false)
            .context("native STOP ports")?;
        let prompts = effects(&self.lanes);
        let agent = NativeAgent {
            pool,
            rows: &rows,
            status: &runtime.status,
            models: &UnusedModels,
            prompts: &prompts,
            binding: Some(binding()),
        };
        let host = NativeAgentHost {
            agent: &agent,
            stop: &stop,
            services: &*self.lanes.agent_host,
        };
        let mut event = stop_event();
        event.event_type = HookEventType::AfterAgent;
        event.lifecycle.turn_disposition = TurnDisposition::Completed;
        event
            .data
            .insert("last_assistant_message".into(), json!(ANSWER));
        host.mirror_completed_turn(&event)
            .await
            .map_err(|error| anyhow::anyhow!("AfterAgent completion method: {error:?}"))?;
        Ok(())
    }

    async fn join_jobs(&self) -> anyhow::Result<()> {
        tokio::time::timeout(
            Duration::from_secs(12),
            self.fixture.handles.recovery.join_test_jobs(),
        )
        .await??;
        Ok(())
    }

    fn assert_one_read(&mut self, attached: bool) {
        let reads: Vec<_> = std::iter::from_fn(|| self.reads.try_recv().ok()).collect();
        assert_eq!(
            reads,
            [(SESSION.to_string(), attached)],
            "the completion job must read exactly the admitted session"
        );
    }

    fn assert_worker_healthy(&self) {
        assert!(
            !self.worker.is_finished(),
            "the delivery worker rejected an operation"
        );
    }

    fn complete_frames(&mut self) -> usize {
        std::iter::from_fn(|| self.frames.try_recv().ok())
            .filter(|frame| frame["complete"] == true)
            .count()
    }
}

impl Drop for MirrorFixture {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

struct Probe {
    owner: Arc<dyn CommsMirrorRead>,
    reads: mpsc::UnboundedSender<(String, bool)>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
    read_error: bool,
}

impl CommsMirrorRead for Probe {
    fn has_transcript_mirror_attachment<'a>(&'a self, session_id: &'a str) -> Read<'a, bool> {
        Box::pin(async move {
            let result = self
                .owner
                .has_transcript_mirror_attachment(session_id)
                .await;
            let _ = self
                .reads
                .send((session_id.to_owned(), matches!(result, Ok(true))));
            let release = self.release.lock().expect("read gate lock").take();
            if let Some(release) = release {
                let _ = release.await;
            }
            if self.read_error {
                return Unbound.has_transcript_mirror_attachment(session_id).await;
            }
            result
        })
    }

    fn transcript_delivery<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> Read<'a, Option<TranscriptDelivery>> {
        panic!("Stop only reads attachment mode");
    }
}

#[test]
fn mirror_targets_unattached_stop_publishes_only_on_ordinary_poll() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let owner = LiveOwner::open(&fixture).await?;
        let mut mirror = MirrorFixture::new(fixture, Some(owner), false, None).await?;
        mirror.stop(TurnDisposition::Completed, false).await?;
        mirror.join_jobs().await?;
        assert_eq!(
            mirror.complete_frames(),
            0,
            "Stop must not force a complete frame for an unattached turn"
        );
        mirror.assert_one_read(false);
        mirror
            .owner
            .as_ref()
            .context("live owner")?
            .assert_negative_reads()
            .await?;
        mirror
            .lanes
            .processor()
            .context("native processor")?
            .process(SESSION, false)
            .await
            .map_err(|error| anyhow::anyhow!("ordinary poll: {error:?}"))?;
        let frame = mirror.frames.try_recv()?;
        assert_eq!(frame["complete"], false);
        assert_eq!(frame["session_id"], SESSION.to_string());
        assert!(frame["message"].to_string().contains(ANSWER));
        assert!(mirror.frames.try_recv().is_err());
        mirror.assert_worker_healthy();
        Ok(())
    })
}

fn completed_attachment(
    conversation: &'static str,
    check: impl FnOnce(usize),
) -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let owner = LiveOwner::open(&fixture).await?;
        owner.attach(conversation, SESSION).await?;
        let mut mirror = MirrorFixture::new(fixture, Some(owner), false, None).await?;
        mirror.stop(TurnDisposition::Completed, false).await?;
        mirror.join_jobs().await?;
        mirror.assert_one_read(true);
        check(mirror.complete_frames());
        mirror.assert_worker_healthy();
        Ok(())
    })
}

#[test]
fn mirror_targets_attached_stop_flushes_once() -> anyhow::Result<()> {
    completed_attachment("dm:4101", |frames| assert_eq!(frames, 1))
}

#[test]
fn mirror_targets_topic_attachment_flushes_once() -> anyhow::Result<()> {
    completed_attachment("topic:4102:3", |frames| assert_eq!(frames, 1))
}

#[test]
fn mirror_targets_memory_only_group_attachment_flushes_once() -> anyhow::Result<()> {
    completed_attachment("group:4103", |frames| assert_eq!(frames, 1))
}

#[test]
fn mirror_targets_read_failure_falls_back_to_one_flush() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let owner = LiveOwner::open(&fixture).await?;
        let mut mirror = MirrorFixture::new(fixture, Some(owner), true, None).await?;
        mirror.stop(TurnDisposition::Completed, false).await?;
        mirror.join_jobs().await?;
        mirror.assert_one_read(false);
        assert_eq!(mirror.complete_frames(), 1);
        mirror.assert_worker_healthy();
        Ok(())
    })
}

#[test]
fn mirror_targets_absent_reader_preserves_one_flush() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let mut mirror = MirrorFixture::new(fixture, None, false, None).await?;
        mirror.stop(TurnDisposition::Completed, false).await?;
        mirror.join_jobs().await?;
        assert!(mirror.reads.try_recv().is_err());
        assert_eq!(mirror.complete_frames(), 1);
        mirror.assert_worker_healthy();
        Ok(())
    })
}

#[test]
fn mirror_targets_after_agent_completion_uses_same_target_gate() -> anyhow::Result<()> {
    for attached in [false, true] {
        run(PLAIN, async |fixture| {
            let owner = LiveOwner::open(&fixture).await?;
            if attached {
                owner.attach("dm:4101", SESSION).await?;
            }
            let mut mirror = MirrorFixture::new(fixture, Some(owner), false, None).await?;
            mirror.after_agent_completion().await?;
            mirror.join_jobs().await?;
            assert_eq!(
                mirror.complete_frames(),
                usize::from(attached),
                "AfterAgent completion must follow the same target gate"
            );
            mirror.assert_one_read(attached);
            mirror.assert_worker_healthy();
            Ok(())
        })?;
    }
    Ok(())
}

fn changed_binding_suppresses_flush(remove: bool, check: impl FnOnce(usize)) -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let owner = LiveOwner::open(&fixture).await?;
        owner.attach("dm:4101", SESSION).await?;
        let recovery = Arc::clone(&fixture.handles.recovery);
        let (release_tx, release) = oneshot::channel();
        let mut mirror = MirrorFixture::new(fixture, Some(owner), remove, Some(release)).await?;
        tokio::time::timeout(
            Duration::from_secs(3),
            mirror.stop(TurnDisposition::Completed, false),
        )
        .await
        .context("Stop should reply while the attachment read is pending")??;
        let job = recovery.join_test_jobs();
        tokio::pin!(job);
        let entered = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::select! {
                biased;
                entered = mirror.reads.recv() => Ok(entered),
                result = &mut job => result.map(|()| None),
            }
        })
        .await??;
        assert_eq!(
            entered,
            Some((SESSION.to_string(), true)),
            "the completion job must enter the attached read before finishing"
        );
        assert_eq!(mirror.complete_frames(), 0, "the read is still pending");
        let client = mirror.fixture.pool().get().await?;
        let changed = if remove {
            client
                .execute("DELETE FROM sessions WHERE id = $1", &[&SESSION])
                .await?
        } else {
            client
                .execute(
                    "UPDATE sessions SET external_id = 'rebound-stop-fixture' WHERE id = $1",
                    &[&SESSION],
                )
                .await?
        };
        assert_eq!(changed, 1);
        drop(client);
        release_tx.send(()).expect("the read awaits release");
        tokio::time::timeout(Duration::from_secs(12), &mut job).await??;
        check(mirror.complete_frames());
        assert!(
            mirror.requests.try_recv().is_err(),
            "no delivery call on a stale binding"
        );
        mirror.assert_worker_healthy();
        Ok(())
    })
}

#[test]
fn mirror_targets_rebound_session_does_not_flush() -> anyhow::Result<()> {
    changed_binding_suppresses_flush(false, |frames| assert_eq!(frames, 0))
}

#[test]
fn mirror_targets_removed_session_does_not_flush() -> anyhow::Result<()> {
    changed_binding_suppresses_flush(true, |frames| assert_eq!(frames, 0))
}

#[test]
fn mirror_targets_incomplete_and_subagent_turns_never_read_owner() -> anyhow::Result<()> {
    run(PLAIN, async |fixture| {
        let owner = LiveOwner::open(&fixture).await?;
        owner.attach("dm:4101", SESSION).await?;
        let mut mirror = MirrorFixture::new(fixture, Some(owner), false, None).await?;
        mirror.stop(TurnDisposition::Unknown, false).await?;
        mirror.stop(TurnDisposition::Completed, true).await?;
        mirror.join_jobs().await?;
        assert!(mirror.reads.try_recv().is_err());
        assert_eq!(mirror.complete_frames(), 0);
        mirror.assert_worker_healthy();
        Ok(())
    })
}
