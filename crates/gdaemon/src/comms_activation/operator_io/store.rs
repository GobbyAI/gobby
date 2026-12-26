//! Durable bindings, scoped session reads and the selected adapter's writeback.

use super::{
    ActiveChannel, ActiveChannels, AdapterError, Arc, BindingComms, BindingSession, BoxFut,
    ChannelConfig, ChannelConfigWriter, ChannelRuntime, FallbackComms, FallbackSession, Map, Mutex,
    NativeSend, Outgoing, Path, PathBuf, Pool, Row, RuntimeView, SendError, StoreError,
    TELEGRAM_AGENT_TARGETS, Uuid, Value, open_transcript,
};
use gobby_comms::inbound::OperatorSessions;
use gobby_comms::store;
use gobby_core::postgres_pool::FenceCapture;
use gobby_sessions::variables::effective_agent_role;
use gobby_templates::{DefinitionUnread, enabled_definition};

tokio::task_local! {
    /// The channel selection an agent-menu press was admitted against. A target write made
    /// in its scope commits only while that exact selection is still active.
    pub(super) static ADMITTED: ActiveChannel;
}

#[derive(Clone)]
pub(super) struct OperatorStore {
    pub(super) pool: Arc<Pool>,
    pub(super) machine: Uuid,
    pub(super) view: Arc<RuntimeView>,
    pub(super) sender: NativeSend,
    pub(super) roots: Arc<[PathBuf]>,
    pub(super) writes: Arc<Mutex<()>>,
}

impl OperatorStore {
    pub(super) fn runtime(&self) -> Option<Arc<ChannelRuntime>> {
        self.view.0.get()?.upgrade()
    }

    pub(super) fn select(&self, id: Uuid) -> Option<ActiveChannel> {
        self.view
            .active_channels()
            .into_iter()
            .find(|entry| entry.config.id == id)
    }

    fn mirror(&self, selected: &ActiveChannel, values: &Map<String, Value>) {
        if let Some(runtime) = self.runtime() {
            runtime.apply_active_config_patch(selected, values);
        }
    }
}

impl ChannelConfigWriter for OperatorStore {
    fn update(&self, id: Uuid, values: Map<String, Value>) -> BoxFut<'_, Result<(), AdapterError>> {
        let store = self.clone();
        Box::pin(async move {
            tokio::spawn(FenceCapture::carry(async move {
                let _write = store.writes.lock().await;
                let selected = store.select(id).ok_or(StoreError::Insert)?;
                store
                    .pool
                    .transaction(None, async |tx| {
                        let changed = tx
                            .execute(
                                "UPDATE comms_channels SET config_json = config_json || $2
                     WHERE id = $1 AND enabled AND channel_type = 'telegram'",
                                &[&id, &Value::Object(values.clone())],
                            )
                            .await?;
                        if changed != 1 {
                            return Err(StoreError::Insert);
                        }
                        Ok(())
                    })
                    .await?;
                store.mirror(&selected, &values);
                Ok::<(), StoreError>(())
            }))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| {
                AdapterError::Transient("Telegram configuration storage unavailable".into())
            })
        })
    }
}

impl BindingComms for OperatorStore {
    fn active_channel<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async { Ok(self.view.active_channel(name).map(|entry| entry.config)) })
    }

    fn stored_channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(store::channel_by_name(&self.pool, name))
    }

    fn channel(&self, id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            let row = self
                .pool
                .get()
                .await?
                .query_opt("SELECT name FROM comms_channels WHERE id = $1", &[&id])
                .await?;
            let Some(row) = row else { return Ok(None) };
            let name: String = row.try_get(0)?;
            Ok(store::channel_by_name(&self.pool, &name)
                .await?
                .filter(|row| row.id == id))
        })
    }

    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<BindingSession>, StoreError>> {
        Box::pin(async move {
            let row = self
                .pool
                .get()
                .await?
                .query_opt(
                    "SELECT status, source, session_type, project_id, transcript_path FROM sessions
                 WHERE id = $1 AND machine_id = $2",
                    &[&id, &self.machine],
                )
                .await?;
            row.map(|row| {
                Ok(BindingSession {
                    id,
                    status: row.try_get(0)?,
                    source: row.try_get(1)?,
                    session_type: row.try_get(2)?,
                    project_id: row.try_get(3)?,
                    transcript_path: row.try_get(4)?,
                })
            })
            .transpose()
        })
    }

    fn set_telegram_agent_target<'a>(
        &'a self,
        id: Uuid,
        conversation: &'a str,
        session: Option<Uuid>,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let store = self.clone();
            let conversation = conversation.to_owned();
            let admitted = ADMITTED.try_with(ActiveChannel::clone).ok();
            tokio::spawn(FenceCapture::carry(async move {
                let _write = store.writes.lock().await;
                let selected = store.select(id).ok_or(StoreError::Insert)?;
                // A reconnect since the press's admission refuses it before anything is written.
                if admitted.is_some_and(|admitted| !Arc::ptr_eq(&admitted.adapter, &selected.adapter)) {
                    return Err(StoreError::Insert);
                }
                let target = session.map(|id| id.to_string());
                let targets = store.pool.transaction(None, async |tx| {
                    let row = tx.query_opt(
                    "UPDATE comms_channels SET config_json = jsonb_set(config_json, '{telegram_agent_targets}',
                        CASE WHEN $3::text IS NULL THEN COALESCE(config_json->'telegram_agent_targets', '{}'::jsonb) - $2::text
                        ELSE COALESCE(config_json->'telegram_agent_targets', '{}'::jsonb) || jsonb_build_object($2::text, $3::text) END)
                     WHERE id = $1 AND enabled AND channel_type = 'telegram'
                     RETURNING config_json->'telegram_agent_targets'",
                    &[&id, &conversation, &target],
                    ).await?.ok_or(StoreError::Insert)?;
                    Ok::<_, StoreError>(row.try_get(0)?)
                }).await?;
                store.mirror(&selected, &Map::from_iter([(TELEGRAM_AGENT_TARGETS.into(), targets)]));
                Ok(())
            })).await.map_err(|_| StoreError::Insert)?
        })
    }

    fn cancel_transcript_messages(&self, session: Uuid) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| {
                    tx.execute(
                        "UPDATE comms_messages SET status = 'cancelled',
                   error = 'Transcript attachment changed before delivery'
                 WHERE session_id = $1 AND metadata_json ? 'transcript_message_id'
                   AND status IN ('pending', 'failed')",
                        &[&session],
                    )
                    .await?;
                    Ok(())
                })
                .await
        })
    }

    fn transcript_offset<'a>(&'a self, path: &'a str) -> BoxFut<'a, u64> {
        let (roots, path) = (self.roots.clone(), PathBuf::from(path));
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                open_transcript(&roots, Path::new(&path))
                    .and_then(|file| file.metadata().ok())
                    .map_or(0, |metadata| metadata.len())
            })
            .await
            .unwrap_or(0)
        })
    }

    /// A commit task keeps the press's admitted selection and the lease its caller was admitted
    /// under, both of which a bare spawn would drop.
    fn spawn_commit(&self, commit: BoxFut<'static, ()>) -> tokio::task::JoinHandle<()> {
        let commit = FenceCapture::carry(commit);
        match ADMITTED.try_with(ActiveChannel::clone) {
            Ok(admitted) => tokio::spawn(ADMITTED.scope(admitted, commit)),
            Err(_) => tokio::spawn(commit),
        }
    }
}

pub(super) struct ProjectSessions<'a> {
    pub(super) store: &'a OperatorStore,
    pub(super) project: Uuid,
}

const SESSION_COLUMNS: &str = "id, status, session_type, agent_run_id::text, agent_depth, source, machine_id::text, project_id";
pub(super) const LIVE: &[&str] = &[
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

fn fallback(row: Row) -> Result<FallbackSession, StoreError> {
    Ok(FallbackSession {
        id: row.try_get(0)?,
        status: row.try_get(1)?,
        session_type: row.try_get(2)?,
        agent_run_id: row.try_get(3)?,
        agent_depth: i64::from(row.try_get::<_, Option<i32>>(4)?.unwrap_or_default()),
        source: row.try_get(5)?,
        machine_id: row.try_get(6)?,
        project_id: row.try_get(7)?,
    })
}

impl ProjectSessions<'_> {
    pub(super) async fn eligible(
        &self,
        row: &FallbackSession,
        automatic: bool,
    ) -> Result<bool, StoreError> {
        if !LIVE.contains(&row.status.as_str())
            || row.project_id != Some(self.project)
            || row.session_type.as_deref() == Some("web_chat")
            || matches!(
                row.source.as_str(),
                "comms" | "web-chat" | "web_chat" | "system"
            )
        {
            return Ok(false);
        }
        if !automatic && row.agent_depth == 0 && row.agent_run_id.is_none() {
            return Ok(true);
        }
        let role = effective_agent_role(&self.store.pool, row.id, Some(self.project))
            .await
            .map_err(|_| StoreError::Insert)?
            .flatten();
        let Some(role) = role.as_ref().and_then(Value::as_str) else {
            return Ok(false);
        };
        match enabled_definition(&self.store.pool, role, self.project).await {
            Ok(definition) => Ok(definition
                .is_some_and(|definition| definition.holds("auto_attach_operator_conversations"))),
            Err(DefinitionUnread::Invalid) => Ok(false),
            Err(DefinitionUnread::Failed) => Err(StoreError::Insert),
        }
    }
}

impl OperatorSessions for ProjectSessions<'_> {
    fn live_project_sessions(
        &self,
        project_id: Uuid,
        limit: usize,
    ) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        if project_id != self.project {
            return Box::pin(async { Ok(Vec::new()) });
        }
        self.live_sessions(limit)
    }
}

impl FallbackComms for ProjectSessions<'_> {
    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<FallbackSession>, StoreError>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT {SESSION_COLUMNS} FROM sessions WHERE machine_id = $1 AND project_id = $2 AND id = $3"
            );
            self.store
                .pool
                .get()
                .await?
                .query_opt(&sql, &[&self.store.machine, &self.project, &id])
                .await?
                .map(fallback)
                .transpose()
        })
    }

    fn children(&self, id: Uuid) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT {SESSION_COLUMNS} FROM sessions WHERE machine_id = $1 AND project_id = $2 AND parent_session_id = $3 ORDER BY created_at, id"
            );
            self.store
                .pool
                .get()
                .await?
                .query(&sql, &[&self.store.machine, &self.project, &id])
                .await?
                .into_iter()
                .map(fallback)
                .collect()
        })
    }

    fn live_sessions(&self, limit: usize) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        Box::pin(async move {
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);
            let sql = format!(
                "SELECT {SESSION_COLUMNS} FROM sessions WHERE machine_id = $1 AND project_id = $2 AND status = ANY($3) ORDER BY updated_at DESC, id DESC LIMIT $4"
            );
            self.store
                .pool
                .get()
                .await?
                .query(&sql, &[&self.store.machine, &self.project, &LIVE, &limit])
                .await?
                .into_iter()
                .map(fallback)
                .collect()
        })
    }

    fn clear_attempt(&self, id: Uuid) -> BoxFut<'_, Result<Option<Value>, StoreError>> {
        Box::pin(async move {
            let row = self
                .store
                .pool
                .get()
                .await?
                .query_opt(
                    "SELECT v.variables->'clear_attempt' FROM sessions s
                 JOIN session_variables v ON v.session_id = s.id
                 WHERE s.id = $1 AND s.project_id = $2 AND s.machine_id = $3",
                    &[&id, &self.project, &self.store.machine],
                )
                .await?;
            Ok(row.map(|row| row.try_get(0)).transpose()?.flatten())
        })
    }

    fn can_auto_attach<'a>(
        &'a self,
        row: &'a FallbackSession,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(self.eligible(row, true))
    }

    fn channel(&self, id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .store
                .channel(id)
                .await?
                .filter(|row| super::operator_project(row) == Some(self.project)))
        })
    }

    fn send_message<'a>(
        &'a self,
        name: &'a str,
        content: &'a str,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), SendError>> {
        Box::pin(async move {
            let entry = self
                .store
                .view
                .active_channel(name)
                .filter(|entry| super::operator_project(&entry.config) == Some(self.project))
                .ok_or(SendError::Unavailable)?;
            let outgoing = Outgoing::text(content, None, metadata, None);
            match self.store.sender.deliver(entry, outgoing).await {
                Ok(message) if message.status == "sent" => Ok(()),
                Ok(_) | Err(_) => Err(SendError::Unavailable),
            }
        })
    }
}
