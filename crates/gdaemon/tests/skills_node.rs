use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use gobby_daemon::{
    node_commands::{
        CONTRACT_VERSION, CommandTag, ReplyFrame, ReplyResult, round_trip_json,
        skills::{
            CheckoutId, SkillsCancelCommand, SkillsCancelName, SkillsCancelPayload,
            SkillsLocalCommand, SkillsLocalName, SkillsLocalPayload, SkillsLocalResult,
            SkillsOperation, SkillsScope,
        },
    },
    nodes::{
        agents::{NodeAgents, launch::LaunchContext, sandbox::runtime::SrtInstallation},
        channel::{ChannelTiming, serve_channel_with_skills},
        skills::{SelectedCheckout, SkillsEffect, SkillsEffectFailure},
    },
};
use gobby_skills::local::{LocalEffectError, write_node_document};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    io::DuplexStream,
    sync::{Notify, watch},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::Role},
};
use uuid::Uuid;

const DOCUMENT: &str = "skills/sample/SKILL.md";
const WAIT: Duration = Duration::from_secs(20);

#[derive(Default)]
struct DocumentEffect {
    held: Arc<Notify>,
}

impl SkillsEffect for DocumentEffect {
    fn execute(
        &self,
        checkout: SelectedCheckout,
        operation: SkillsOperation,
        mut cancelled: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<SkillsLocalResult, SkillsEffectFailure>> {
        let held = self.held.clone();
        Box::pin(async move {
            let SkillsOperation::WriteDocument {
                relative_path,
                document,
            } = operation
            else {
                return Err(SkillsEffectFailure::InvalidInput);
            };
            // Stop the held operation before it can enter the publication call.
            if document == b"held" {
                held.notify_one();
                let _ = cancelled.wait_for(|cancelled| *cancelled).await;
            }
            write_node_document(
                checkout.project_id,
                &checkout.root,
                Path::new(&relative_path),
                &document,
                || *cancelled.borrow(),
            )
            .map_err(|error| match error {
                LocalEffectError::NodeUnavailable => SkillsEffectFailure::Unavailable,
                _ => SkillsEffectFailure::Io,
            })?;
            Ok(SkillsLocalResult::Written)
        })
    }
}

fn prepare_checkout(root: &Path, project_id: Uuid, initial: &[u8]) -> Result<()> {
    fs::create_dir_all(root.join(".gobby"))?;
    fs::write(
        root.join(".gobby/project.json"),
        json!({ "id": project_id }).to_string(),
    )?;
    let document = root.join(DOCUMENT);
    fs::create_dir_all(document.parent().context("document parent")?)?;
    fs::write(document, initial)?;
    Ok(())
}

fn write_request(scope: SkillsScope, document: &[u8]) -> Result<SkillsLocalCommand> {
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let max_run_ms = u64::try_from(WAIT.as_millis())?;
    Ok(SkillsLocalCommand {
        frame_type: CommandTag,
        v: CONTRACT_VERSION,
        request_id: Uuid::new_v4(),
        command: SkillsLocalName,
        payload: SkillsLocalPayload {
            scope,
            deadline_unix_ms: now + max_run_ms,
            max_run_ms,
            operation: SkillsOperation::WriteDocument {
                relative_path: DOCUMENT.into(),
                document: document.to_vec(),
            },
        },
    })
}

async fn send(peer: &mut WebSocketStream<DuplexStream>, frame: &impl Serialize) -> Result<()> {
    timeout(
        WAIT,
        peer.send(Message::Text(serde_json::to_string(frame)?.into())),
    )
    .await??;
    Ok(())
}

async fn reply(peer: &mut WebSocketStream<DuplexStream>) -> Result<Value> {
    timeout(WAIT, async {
        while let Some(message) = peer.next().await {
            if let Message::Text(text) = message? {
                return Ok(serde_json::from_str(&text)?);
            }
        }
        anyhow::bail!("node channel closed before the reply")
    })
    .await?
}

#[tokio::test]
async fn selected_node_only_and_cancel_preserves_existing_frames() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!("fixtures/node_commands/corpus.json"))?;
    let frames = corpus["messages"].as_array().context("legacy frames")?;
    assert!(!frames.is_empty());
    for frame in frames {
        let kind = frame["kind"].as_str().context("frame kind")?;
        let raw = frame["json"].as_str().context("frame JSON")?;
        assert_eq!(round_trip_json(kind, raw)?, raw);
    }

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let selected = base.join("selected");
    let other = base.join("other");
    let home = base.join("node");
    let project_id = Uuid::new_v4();
    let other_project = Uuid::new_v4();
    prepare_checkout(&selected, project_id, b"selected before")?;
    prepare_checkout(&other, other_project, b"other before")?;
    let scope = SkillsScope {
        machine_id: Uuid::new_v4(),
        project_id,
        checkout_id: CheckoutId::for_checkout(project_id, &selected)
            .context("selected checkout")?,
    };
    let agents = Arc::new(NodeAgents::open(&home)?);
    agents.registered.lock().await.extend([
        (selected.clone(), project_id),
        (other.clone(), other_project),
    ]);
    let launch = Arc::new(LaunchContext {
        installation: SrtInstallation {
            root: PathBuf::new(),
            node: PathBuf::new(),
            runner: PathBuf::new(),
        },
        front_door_url: String::new(),
        home,
        path_env: String::new(),
        ambient: Default::default(),
        cache_env: Default::default(),
        daemon_port: 0,
        websocket_port: 0,
        platform: std::env::consts::OS.into(),
    });
    let (peer, node) = tokio::io::duplex(8 * 1024);
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Client, None).await;
    let node = WebSocketStream::from_raw_socket(node, Role::Server, None).await;
    let effect = Arc::new(DocumentEffect::default());
    let (shutdown, stop) = watch::channel(false);
    let worker = tokio::spawn(serve_channel_with_skills(
        node,
        agents,
        launch,
        ChannelTiming::default(),
        scope.machine_id,
        effect.clone(),
        stop,
    ));

    let mut foreign = scope.clone();
    foreign.checkout_id =
        CheckoutId::for_checkout(other_project, &other).context("other checkout")?;
    let mut unavailable = scope.clone();
    unavailable.machine_id = Uuid::new_v4();
    for refused_scope in [foreign, unavailable] {
        let request = write_request(refused_scope, b"must not be written")?;
        send(&mut peer, &request).await?;
        let response = reply(&mut peer).await?;
        assert_eq!(response["request_id"], request.request_id.to_string());
        assert_eq!(response["error"]["code"], "scope_mismatch");
    }

    let held = write_request(scope.clone(), b"held")?;
    send(&mut peer, &held).await?;
    timeout(WAIT, effect.held.notified()).await?;
    let cancel = SkillsCancelCommand {
        frame_type: CommandTag,
        v: CONTRACT_VERSION,
        request_id: Uuid::new_v4(),
        command: SkillsCancelName,
        payload: SkillsCancelPayload {
            scope: scope.clone(),
            original_request_id: held.request_id,
        },
    };
    send(&mut peer, &cancel).await?;
    let stopped = reply(&mut peer).await?;
    assert_eq!(stopped["request_id"], held.request_id.to_string());
    assert_eq!(stopped["error"]["code"], "cancelled");
    let ReplyFrame::Ok(ack) = serde_json::from_value(reply(&mut peer).await?)? else {
        anyhow::bail!("expected cancellation acknowledgement after the terminal reply");
    };
    assert_eq!(ack.request_id, cancel.request_id.to_string());
    assert!(matches!(ack.result, ReplyResult::SkillsCancel(_)));
    assert_eq!(fs::read(selected.join(DOCUMENT))?, b"selected before");
    assert_eq!(fs::read(other.join(DOCUMENT))?, b"other before");

    let write = write_request(scope, b"selected after")?;
    send(&mut peer, &write).await?;
    let response = reply(&mut peer).await?;
    shutdown.send(true)?;
    timeout(WAIT, worker).await??;
    assert_eq!(response["request_id"], write.request_id.to_string());
    let ReplyFrame::Ok(written) = serde_json::from_value(response.clone())? else {
        panic!("expected typed success from the selected Skills checkout: {response}");
    };
    assert_eq!(
        written.result,
        ReplyResult::SkillsLocal(SkillsLocalResult::Written)
    );
    assert_eq!(fs::read(selected.join(DOCUMENT))?, b"selected after");
    assert_eq!(fs::read(other.join(DOCUMENT))?, b"other before");
    Ok(())
}
