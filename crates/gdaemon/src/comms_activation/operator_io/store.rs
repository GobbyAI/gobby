//! Durable bindings, scoped session reads and the selected adapter's writeback.

use super::{
    ActiveChannel, ActiveChannels, AdapterError, Arc, BindingComms, BindingSession, BoxFut,
    ChannelConfig, ChannelConfigWriter, ChannelRuntime, FallbackComms, FallbackSession, Map, Mutex,
    NativeSend, Outgoing, Path, PathBuf, Pool, Row, RuntimeView, SendError, StoreError,
    TELEGRAM_AGENT_TARGETS, Uuid, Value, open_transcript,
};
use gobby_comms::attachments::TranscriptPoint;
use gobby_comms::inbound::OperatorSessions;
use gobby_comms::store;
use gobby_core::postgres_pool::FenceCapture;
use gobby_sessions::variables::effective_agent_role;
use gobby_templates::{DefinitionUnread, enabled_definition};

use crate::comms_activation::native_actions::is_terminal_session;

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
        start: Option<TranscriptPoint>,
        retire_sessions: &'a [Uuid],
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let store = self.clone();
            let conversation = conversation.to_owned();
            let retire_sessions = retire_sessions.to_vec();
            let admitted = ADMITTED.try_with(ActiveChannel::clone).ok();
            tokio::spawn(FenceCapture::carry(async move {
                let _write = store.writes.lock().await;
                let selected = store.select(id).ok_or(StoreError::Insert)?;
                // A reconnect since the press's admission refuses it before anything is written.
                if admitted
                    .is_some_and(|admitted| !Arc::ptr_eq(&admitted.adapter, &selected.adapter))
                {
                    return Err(StoreError::Insert);
                }
                let targets = store::set_telegram_agent_target(
                    &store.pool,
                    id,
                    &conversation,
                    session,
                    start,
                    &retire_sessions,
                )
                .await?;
                store.mirror(
                    &selected,
                    &Map::from_iter([(TELEGRAM_AGENT_TARGETS.into(), targets)]),
                );
                Ok(())
            }))
            .await
            .map_err(|_| StoreError::Insert)?
        })
    }

    /// Needs no active channel, and leaves the active copy alone: every reader of a start takes
    /// the stored row.
    fn store_telegram_agent_start<'a>(
        &'a self,
        id: Uuid,
        conversation: &'a str,
        session: Uuid,
        start: TranscriptPoint,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let store = self.clone();
            let conversation = conversation.to_owned();
            tokio::spawn(FenceCapture::carry(async move {
                let _write = store.writes.lock().await;
                store::store_telegram_agent_start(&store.pool, id, &conversation, session, start)
                    .await
            }))
            .await
            .map_err(|_| StoreError::Insert)?
        })
    }

    fn cancel_transcript_messages(&self, session: Uuid) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(store::cancel_transcript_messages(&self.pool, session))
    }

    fn transcript_point<'a>(&'a self, path: &'a str) -> BoxFut<'a, Option<TranscriptPoint>> {
        let (roots, path) = (self.roots.clone(), PathBuf::from(path));
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let metadata = open_transcript(&roots, Path::new(&path))?.metadata().ok()?;
                Some(TranscriptPoint::end_of(&metadata))
            })
            .await
            .ok()?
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

/// This machine's sessions, of every project as in Python.
pub(super) struct MachineSessions<'a>(pub(super) &'a OperatorStore);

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

impl MachineSessions<'_> {
    /// Whether the seat may be chosen by hand, or with `automatic` attached without a choice,
    /// which only a definition that names the capability allows.
    pub(super) async fn eligible(
        &self,
        row: &FallbackSession,
        automatic: bool,
    ) -> Result<bool, StoreError> {
        if !LIVE.contains(&row.status.as_str())
            || !is_terminal_session(&row.source, row.session_type.as_deref())
        {
            return Ok(false);
        }
        if !automatic && row.agent_depth == 0 && row.agent_run_id.is_none() {
            return Ok(true);
        }
        let Some(project) = row.project_id else {
            return Ok(false);
        };
        let role = effective_agent_role(&self.0.pool, row.id, Some(project))
            .await
            .map_err(|_| StoreError::Insert)?
            .flatten();
        let Some(role) = role.as_ref().and_then(Value::as_str) else {
            return Ok(false);
        };
        let capability = "auto_attach_operator_conversations";
        match enabled_definition(&self.0.pool, role, project).await {
            Ok(definition) => Ok(definition.is_some_and(|definition| {
                if automatic {
                    definition.declares(capability)
                } else {
                    definition.holds(capability)
                }
            })),
            Err(DefinitionUnread::Invalid) => Ok(false),
            Err(DefinitionUnread::Failed) => Err(StoreError::Insert),
        }
    }

    /// The live sessions of `project`, or of every project, newest first.
    async fn live(
        &self,
        project: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<FallbackSession>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE machine_id = $1 AND ($2::uuid IS NULL OR project_id = $2) AND status = ANY($3) ORDER BY updated_at DESC, id DESC LIMIT $4"
        );
        self.0
            .pool
            .get()
            .await?
            .query(&sql, &[&self.0.machine, &project, &LIVE, &limit])
            .await?
            .into_iter()
            .map(fallback)
            .collect()
    }
}

impl OperatorSessions for MachineSessions<'_> {
    fn live_project_sessions(
        &self,
        project_id: Uuid,
        limit: usize,
    ) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        Box::pin(self.live(Some(project_id), limit))
    }
}

impl FallbackComms for MachineSessions<'_> {
    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<FallbackSession>, StoreError>> {
        Box::pin(async move {
            let sql =
                format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE machine_id = $1 AND id = $2");
            self.0
                .pool
                .get()
                .await?
                .query_opt(&sql, &[&self.0.machine, &id])
                .await?
                .map(fallback)
                .transpose()
        })
    }

    fn children(&self, id: Uuid) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT {SESSION_COLUMNS} FROM sessions WHERE machine_id = $1 AND parent_session_id = $2 ORDER BY created_at, id"
            );
            self.0
                .pool
                .get()
                .await?
                .query(&sql, &[&self.0.machine, &id])
                .await?
                .into_iter()
                .map(fallback)
                .collect()
        })
    }

    fn live_sessions(&self, limit: usize) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>> {
        Box::pin(self.live(None, limit))
    }

    fn clear_attempt(&self, id: Uuid) -> BoxFut<'_, Result<Option<Value>, StoreError>> {
        Box::pin(async move {
            let row = self
                .0
                .pool
                .get()
                .await?
                .query_opt(
                    "SELECT v.variables->'clear_attempt' FROM sessions s
                 JOIN session_variables v ON v.session_id = s.id
                 WHERE s.id = $1 AND s.machine_id = $2",
                    &[&id, &self.0.machine],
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
        Box::pin(self.0.channel(id))
    }

    fn send_message<'a>(
        &'a self,
        name: &'a str,
        content: &'a str,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), SendError>> {
        Box::pin(async move {
            let entry = self
                .0
                .view
                .active_channel(name)
                .ok_or(SendError::Unavailable)?;
            let outgoing = Outgoing::text(content, None, metadata, None);
            match self.0.sender.deliver(entry, outgoing).await {
                Ok(message) if message.status == "sent" => Ok(()),
                Ok(_) | Err(_) => Err(SendError::Unavailable),
            }
        })
    }
}
