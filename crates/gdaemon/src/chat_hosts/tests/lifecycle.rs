use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_chat::hosts::launch::{LaunchHistory, ProviderLaunch};
use gobby_chat::hosts::ports::HostPorts;
use gobby_chat::hosts::state::{Callbacks, StorageRole};
use gobby_chat::hosts::{ChatHosts, ProviderHost, StopOutcome};
use gobby_chat::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use gobby_chat::store::{NewMessage, history, save};
use gobby_chat::turn_output::{TurnOutput, TurnStreamError};
use gobby_chat::ws_config::LiveConfig;
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_turn::{TurnChunk, TurnCompletion, TurnHost, TurnRequest, TurnSession};
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::files_home::{Cancel, FilesHome, RelPath};
use gobby_core::route_family::BoxFut;
use gobby_projects::{ProjectServices, attachments};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::{Duration, timeout};
use tower_service::Service;

use super::super::stored::StoredPorts;
use super::*;
use crate::chat_hosts::runtime::{ChatSessionReads, publish};
use crate::websocket::broker::BroadcastBroker;

struct Lifecycle;

impl LifecyclePort for Lifecycle {
    fn evaluate<'a>(
        &'a self,
        _: &'a LifecycleSession,
        _: LifecycleEvent,
        _: Map<String, Value>,
        _: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async {
            LifecyclePass {
                decision: LifecycleDecision::NoDecision,
                prompt_delivery: None,
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        _: &'a mut PromptDelivery,
        _: Instant,
    ) -> LifecycleFuture<'a, std::result::Result<(), LifecycleError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct Frames(Mutex<Vec<Value>>, Notify);

impl WsSender for Frames {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, std::result::Result<(), WsSendRefused>> {
        let result = match frame {
            WsFrame::Text(text) => serde_json::from_str(&text)
                .map(|value| self.0.lock().expect("fixture frames").push(value))
                .map_err(|_| WsSendRefused),
            WsFrame::Binary(_) => Err(WsSendRefused),
        };
        self.1.notify_one();
        Box::pin(async move { result })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, std::result::Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

async fn session_detail(mut reads: Router, session: Uuid) -> Result<Value> {
    let request = Request::builder()
        .uri(format!("/api/sessions/{session}"))
        .extension(Admission::Admitted(Caller::BreakGlass))
        .body(Body::empty())?;
    let response = reads.call(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

struct ChatFixture {
    files: tempfile::TempDir,
    _home: tempfile::TempDir,
    ports: Arc<StoredPorts>,
    runtime: Arc<ChatRuntime>,
    reads: Router,
    projects: ProjectServices,
    frames: Arc<Frames>,
    connection: WsConnection,
}

impl ChatFixture {
    fn new(pool: &Arc<Pool>) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let parent = home.path().canonicalize()?;
        #[cfg(unix)]
        let files = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        #[cfg(not(unix))]
        let files = tempfile::tempdir_in(parent)?;
        FilesHome::hold(files.path()).context("fixture files home must be admissible")?;
        fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
        fs::write(
            home.path().join("bootstrap.yaml"),
            format!(
                "datastore_mode: local\nfiles_home: {}\n",
                json!(files.path())
            ),
        )?;
        let ports = Arc::new(stored::unpublished(pool.clone()));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let parts = |extensions| ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool.clone()),
            config: config.clone(),
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher: config_publisher.clone(),
            startup: None,
            extensions,
        };
        let ctx = FamilyContext::new(parts(Extensions::default()));
        let mut extensions = Extensions::default();
        extensions.insert(Arc::new(Lifecycle) as Arc<dyn LifecyclePort>);
        extensions.insert(BroadcastBroker::default());
        let mut parts = parts(extensions);
        publish(&ctx, &mut parts)?;
        let ctx = FamilyContext::new(parts);
        let runtime = ctx
            .extension::<ChatRuntime>()
            .context("native chat runtime")?;
        let reads = ctx
            .extension::<ChatSessionReads>()
            .context("native Sessions reads")?
            .0
            .clone();
        let frames = Arc::new(Frames::default());
        let connection = WsConnection {
            id: WsConnectionId::new(1),
            caller: Caller::BreakGlass,
            sender: frames.clone(),
        };
        Ok(Self {
            files,
            _home: home,
            ports,
            runtime,
            reads,
            projects: ProjectServices::from_context(&ctx),
            frames,
            connection,
        })
    }

    async fn assert_attachment_content(&self, id: Uuid) -> Result<()> {
        let request = Request::builder()
            .uri(format!("{}/{id}/content", attachments::PATH))
            .extension(Admission::Admitted(Caller::BreakGlass))
            .body(Body::empty())?;
        let Err(response) = attachments::serve(Some(&self.projects), request).await else {
            anyhow::bail!("the native attachment route did not claim the content read");
        };
        assert_eq!(response.status(), StatusCode::OK, "attachment {id}");
        assert_eq!(
            to_bytes(response.into_body(), 64).await?.as_ref(),
            b"fixture"
        );
        Ok(())
    }

    async fn with_scripted_provider(pool: &Arc<Pool>) -> Result<(Self, Arc<ChatHosts>)> {
        let mut chat = Self::new(pool)?;
        let root = chat._home.path().to_str().context("fixture workspace")?;
        pool.get().await?.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &root],
        ).await?;
        let (_publish, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(
                [("web_chat_sandbox.enabled".into(), json!(false))]
                    .into_iter()
                    .collect(),
            ),
        });
        chat.ports = Arc::new(StoredPorts::new(
            pool.clone(),
            MACHINE,
            config,
            Arc::new(|_| {}),
            None,
            (1, 2),
        ));
        let hosts = Arc::new(ChatHosts::with_providers(
            chat.ports.clone(),
            [(
                "claude",
                Arc::new(ScriptedProvider) as Arc<dyn ProviderHost>,
            )]
            .into_iter()
            .collect(),
        ));
        chat.runtime = Arc::new(
            ChatRuntime::default()
                .with_turn_host(hosts.clone())
                .with_turn_storage(pool.clone(), None),
        );
        Ok((chat, hosts))
    }

    async fn send(&self, kind: &'static str, conversation: &str) -> Result<Value> {
        self.runtime
            .handle(
                &self.connection,
                kind,
                json!({"type": kind, "conversation_id": conversation, "session_id": conversation}),
            )
            .await
            .map_err(|_| anyhow::anyhow!("native {kind} frame failed"))?;
        let messages = std::mem::take(&mut *self.frames.0.lock().expect("fixture frames"));
        assert_eq!(messages.len(), 1, "{kind}: {messages:?}");
        messages.into_iter().next().context("native reply")
    }

    async fn status(&self, session: Uuid) -> Result<Value> {
        Ok(session_detail(self.reads.clone(), session).await?["session"]["status"].clone())
    }

    async fn attachment(
        &self,
        pool: &Pool,
        conversation: &str,
        project: Uuid,
    ) -> Result<(Uuid, PathBuf)> {
        let id = Uuid::new_v4();
        let prefix = id.to_string();
        let directory = format!("_personal/attachments/{project}/{}/{id}", &prefix[..2]);
        let relative = format!("{directory}/note.txt");
        let path = self.files.path().join(&relative);
        let files = FilesHome::hold(self.files.path())?;
        files.ensure_dir(&RelPath::new(&directory)?)?;
        files.write_stream(
            &RelPath::new(&relative)?,
            &b"fixture"[..],
            7,
            &Cancel::new(),
        )?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO chat_attachments (id, machine_id, project_id, conversation_id, filename,
                     mime_type, size_bytes, local_path, published)
                 VALUES ($1, $2, $3, $4, 'note.txt', 'text/plain', 7, $5, TRUE)",
                &[&id, &MACHINE, &project, &conversation, &relative],
            )
            .await?;
        drop(client);
        self.assert_attachment_content(id).await?;
        Ok((id, path))
    }
}

async fn store_answer(pool: &Pool, conversation: &str, content: &str) -> Result<Uuid> {
    Ok(save(
        pool,
        &NewMessage {
            conversation_id: conversation,
            role: "assistant",
            content,
            seq: None,
            tool_calls: None,
            content_blocks: None,
            metadata: None,
        },
    )
    .await?)
}

async fn owner_batch(owner_url: &str, sql: &'static str) -> Result<()> {
    let owner_url = owner_url.to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        connect_readwrite_without_grant(&owner_url)?.batch_execute(sql)?;
        Ok(())
    })
    .await?
}

#[test]
fn websocket_clear_removes_stored_messages_before_marker_consumption() -> Result<()> {
    database(async |pool| {
        let target = target(CHAT);
        let conversation = &target.conversation_id;
        let other = OTHER_CHAT.to_string();
        let chat = ChatFixture::new(&pool)?;
        store_answer(&pool, conversation, "old answer").await?;
        store_answer(&pool, &other, "other answer").await?;
        let (attachment, path) = chat.attachment(&pool, conversation, PROJECT).await?;
        let (_, other_path) = chat.attachment(&pool, &other, OTHER_PROJECT).await?;
        let (terminal_attachment, terminal_path) =
            chat.attachment(&pool, conversation, PROJECT).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE chat_attachments SET conversation_id = NULL, target_session_id = $2,
                     bound_at = clock_timestamp() WHERE id = $1",
                &[&terminal_attachment, &CHAT],
            )
            .await?;
        chat.assert_attachment_content(terminal_attachment).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE chat_attachment_cleanup_fences
                 SET state = 'active', token = $2, owner = 'clear_chat', claimed_at = clock_timestamp()
                 WHERE scope_kind = 'conversation' AND scope_id = $1",
                &[&conversation, &Uuid::new_v4()],
            )
            .await?;
        assert_eq!(
            chat.send("clear_chat", conversation).await?["type"],
            "error"
        );
        assert_eq!(history(&pool, conversation, 0, 10).await?.messages.len(), 1);
        assert!(path.is_file());
        pool.get()
            .await?
            .execute(
                "UPDATE chat_attachment_cleanup_fences
                 SET claimed_at = clock_timestamp() - interval '61 seconds'
                 WHERE scope_kind = 'conversation' AND scope_id = $1",
                &[&conversation],
            )
            .await?;
        assert_eq!(
            chat.send("clear_chat", conversation).await?,
            json!({"type": "chat_cleared", "conversation_id": conversation})
        );
        assert_eq!(chat.status(CHAT).await?, "completed");
        assert_eq!(chat.status(OTHER_CHAT).await?, "active");

        assert!(
            !chat
                .ports
                .activate(&target, Some("wrong-provider-id"))
                .await
                .map_err(anyhow::Error::msg)?
        );
        let cleared = chat
            .ports
            .read(conversation, None)
            .await
            .map_err(anyhow::Error::msg)?
            .context("retained cleared session")?;
        assert_eq!(
            cleared.cleared_external_id.as_deref(),
            Some("first-provider-id")
        );
        assert!(
            history(&pool, conversation, 0, 10)
                .await?
                .messages
                .is_empty(),
            "clear must erase persisted history before any activation consumes its marker"
        );
        assert_eq!(history(&pool, &other, 0, 10).await?.messages.len(), 1);
        assert!(!path.try_exists()?);
        assert_eq!(fs::read_to_string(other_path)?, "fixture");
        assert_eq!(fs::read_to_string(terminal_path)?, "fixture");
        chat.assert_attachment_content(terminal_attachment).await?;
        let client = pool.get().await?;
        assert!(
            client
                .query_opt(
                    "SELECT id FROM chat_attachments WHERE id = $1 AND target_session_id = $2
                     AND conversation_id IS NULL AND message_id IS NULL AND bound_at IS NOT NULL",
                    &[&terminal_attachment, &CHAT],
                )
                .await?
                .is_some(),
            "clear must leave the watched-terminal binding in place"
        );
        assert!(
            client
                .query_opt(
                    "SELECT id FROM chat_attachments WHERE id = $1",
                    &[&attachment]
                )
                .await?
                .is_none()
        );
        drop(client);
        assert!(
            chat.ports
                .activate(&target, cleared.cleared_external_id.as_deref())
                .await
                .map_err(anyhow::Error::msg)?
        );
        store_answer(&pool, conversation, "new answer").await?;
        assert_eq!(history(&pool, conversation, 0, 10).await?.messages.len(), 1);
        Ok(())
    })
}

#[test]
fn websocket_clear_rolls_back_history_when_the_marker_write_fails() -> Result<()> {
    database_with_owner(async |pool, owner_url| {
        let conversation = CHAT.to_string();
        let chat = ChatFixture::new(&pool)?;
        let message = store_answer(&pool, &conversation, "old answer").await?;
        let (attachment, path) = chat.attachment(&pool, &conversation, PROJECT).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE chat_attachments SET conversation_id = NULL, message_id = $2 WHERE id = $1",
                &[&attachment, &message.to_string()],
            )
            .await?;
        chat.assert_attachment_content(attachment).await?;
        owner_batch(
            &owner_url,
            "CREATE FUNCTION reject_clear_fixture() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'fixture refuses clear status'; END $$;
                 CREATE TRIGGER reject_clear_fixture BEFORE UPDATE OF status ON sessions
                 FOR EACH ROW WHEN (NEW.status = 'completed') EXECUTE FUNCTION reject_clear_fixture()",
        )
        .await?;

        assert_eq!(
            chat.send("clear_chat", &conversation).await?["type"],
            "error"
        );
        assert_eq!(chat.status(CHAT).await?, "active");
        let row = chat
            .ports
            .read(&conversation, None)
            .await
            .map_err(anyhow::Error::msg)?
            .context("the original session remains")?;
        assert!(row.cleared_external_id.is_none());
        assert!(path.is_file());
        let binding: Option<String> = pool
            .get()
            .await?
            .query_one(
                "SELECT conversation_id FROM chat_attachments WHERE id = $1",
                &[&attachment],
            )
            .await?
            .try_get(0)?;
        assert!(binding.is_none(), "the attachment binding must roll back");
        assert_eq!(
            history(&pool, &conversation, 0, 10).await?.messages.len(),
            1
        );

        owner_batch(
            &owner_url,
            "DROP TRIGGER reject_clear_fixture ON sessions; DROP FUNCTION reject_clear_fixture();",
        )
        .await?;
        assert_eq!(
            chat.send("clear_chat", &conversation).await?["type"],
            "chat_cleared"
        );
        assert!(
            history(&pool, &conversation, 0, 10)
                .await?
                .messages
                .is_empty()
        );
        assert!(!path.exists());
        assert!(
            pool.get()
                .await?
                .query_opt(
                    "SELECT id FROM chat_attachments WHERE id = $1",
                    &[&attachment],
                )
                .await?
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn websocket_delete_expires_live_and_historical_chats_and_keeps_history() -> Result<()> {
    database(async |pool| {
        let chat = ChatFixture::new(&pool)?;
        let live = CHAT.to_string();
        let historical = OTHER_CHAT.to_string();
        store_answer(&pool, &live, "live answer").await?;
        store_answer(&pool, &historical, "historical answer").await?;
        chat.runtime.register_conversation(
            live.clone(),
            LiveConversation {
                project_id: PROJECT.to_string(),
                session_id: live.clone(),
                last_activity: chrono::Utc::now(),
            },
        );
        assert_eq!(
            chat.send("delete_chat", &live).await?["type"],
            "chat_deleted"
        );
        assert_eq!(
            chat.send("delete_chat", &historical).await?["type"],
            "chat_deleted"
        );
        assert_eq!(chat.status(CHAT).await?, "expired");
        assert_eq!(chat.status(OTHER_CHAT).await?, "expired");
        assert_eq!(history(&pool, &live, 0, 10).await?.messages.len(), 1);
        assert_eq!(history(&pool, &historical, 0, 10).await?.messages.len(), 1);
        Ok(())
    })
}

struct ScriptedProvider;

impl ProviderHost for ScriptedProvider {
    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            if matches!(
                request.request_id.as_str(),
                "refused-launch" | "after-clear"
            ) {
                assert!(launch.provider_resume_id.is_none());
                assert!(matches!(launch.history, LaunchHistory::None));
            }
            if request.request_id == "refused-launch" {
                return Err("scripted launch refusal".into());
            }
            Ok(TurnSession {
                config: LiveConfig {
                    mode: launch.permission_mode,
                    provider: Some("claude".into()),
                    ..LiveConfig::default()
                },
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                session_ref: "fixture#1".into(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
        _: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            output
                .chunk(TurnChunk {
                    content: format!("answer: {}", request.content),
                    content_blocks: vec![],
                })
                .await
                .map_err(|_| TurnStreamError::OutputClosed)?;
            Ok(TurnCompletion {
                sdk_session_id: format!("provider-{}", request.request_id),
                tool_calls_count: 0,
                usage: None,
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn stop<'a>(
        &'a self,
        _: &'a gobby_chat::ws_turn::TurnIdentity,
    ) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async { Ok(StopOutcome::Stopped) })
    }
}

async fn scripted_message(
    chat: &ChatFixture,
    conversation: &str,
    request: &str,
) -> Result<Vec<Value>> {
    chat.runtime
        .handle(
            &chat.connection,
            "chat_message",
            json!({
                "type": "chat_message", "conversation_id": conversation, "session_id": conversation,
                "request_id": request, "content": request, "provider": "claude",
            }),
        )
        .await
        .map_err(|_| anyhow::anyhow!("native chat_message frame failed"))?;
    timeout(Duration::from_secs(10), async {
        loop {
            let changed = chat.frames.1.notified();
            {
                let mut frames = chat.frames.0.lock().expect("fixture frames");
                if frames.iter().any(|frame| {
                    frame["request_id"] == request
                        && (frame["done"] == true
                            || frame["type"] == "chat_error"
                            || frame["type"] == "error")
                }) {
                    return std::mem::take(&mut *frames);
                }
            }
            changed.await;
        }
    })
    .await
    .context("waiting for final WebSocket frame")
}

#[test]
fn websocket_clear_refuses_a_late_provider_save_and_relaunches_without_old_history() -> Result<()> {
    database(async |pool| {
        let (chat, hosts) = ChatFixture::with_scripted_provider(&pool).await?;
        let target = target(CHAT);
        let conversation = &target.conversation_id;

        let first = scripted_message(&chat, conversation, "before-clear").await?;
        assert!(
            first
                .iter()
                .any(|frame| frame["content"] == "answer: before-clear"),
            "{first:?}"
        );
        let late = hosts
            .storage_owner(&target)
            .context("original provider write owner")?;
        assert_eq!(
            chat.send("clear_chat", conversation).await?["type"],
            "chat_cleared"
        );
        assert!(
            history(&pool, conversation, 0, 10)
                .await?
                .messages
                .is_empty()
        );
        assert!(
            late.append(&pool, StorageRole::Assistant, "late provider output", None)
                .await?
                .is_none()
        );

        let failure = scripted_message(&chat, conversation, "refused-launch").await?;
        assert!(
            failure.iter().any(|frame| frame.get("error").is_some()),
            "{failure:?}"
        );
        let row = chat
            .ports
            .read(conversation, None)
            .await
            .map_err(anyhow::Error::msg)?
            .context("cleared row")?;
        assert!(row.cleared_external_id.is_some());
        assert!(
            history(&pool, conversation, 0, 10)
                .await?
                .messages
                .is_empty()
        );

        let next = scripted_message(&chat, conversation, "after-clear").await?;
        assert!(
            next.iter()
                .any(|frame| frame["content"] == "answer: after-clear"),
            "{next:?}"
        );
        assert!(
            late.append(&pool, StorageRole::Assistant, "late provider output", None)
                .await?
                .is_none()
        );
        let history = history(&pool, conversation, 0, 10).await?;
        let contents: Vec<_> = history
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(contents, ["after-clear", "answer: after-clear"]);
        assert!(
            chat.ports
                .read(conversation, None)
                .await
                .map_err(anyhow::Error::msg)?
                .context("relaunched row")?
                .cleared_external_id
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn websocket_reactivates_an_expired_chat_before_saving_its_next_message() -> Result<()> {
    database(async |pool| {
        let (chat, _hosts) = ChatFixture::with_scripted_provider(&pool).await?;
        let conversation = CHAT.to_string();
        assert_eq!(
            chat.send("delete_chat", &conversation).await?["type"],
            "chat_deleted"
        );
        assert_eq!(chat.status(CHAT).await?, "expired");
        let expired = chat
            .ports
            .read(&conversation, None)
            .await
            .map_err(anyhow::Error::msg)?
            .context("expired chat row")?;
        assert!(expired.cleared_external_id.is_none());

        let reply = scripted_message(&chat, &conversation, "after-expiry").await?;
        assert!(
            reply
                .iter()
                .any(|frame| frame["content"] == "answer: after-expiry"),
            "{reply:?}"
        );
        let history = history(&pool, &conversation, 0, 10).await?;
        let contents: Vec<_> = history
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(contents, ["after-expiry", "answer: after-expiry"]);
        Ok(())
    })
}
