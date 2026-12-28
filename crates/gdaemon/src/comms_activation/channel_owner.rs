//! The dormant native owner of stored channels, their secrets and their adapters.
//!
//! A change commits first, its secrets and its row in one transaction. Then the adapter
//! follows: one task at a time per channel reads the stored row again and applies it, so the
//! last stored row wins in whatever order the requests get there, and no database lock is held
//! while a platform connects.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use chrono::{DateTime, Utc};
use gobby_comms::channels::{
    AddedBy, ChannelCall, ChannelError, ChannelRef, ChannelUpdate, CommsChannels, NewChannel,
};
use gobby_comms::model::{ChannelConfig, python_isoformat};
use gobby_comms::runtime::{ActiveChannels, ChannelRuntime, RetryPolicy};
use gobby_comms::store::{CHANNEL_COLUMNS, StoreError, channel};
use gobby_core::postgres_pool::{FenceCapture, LockTarget, Pool, Transaction, TransactionError};
use gobby_core::write_fence::StaleAuthority;
use gobby_runtime::secret_write::{self, SecretWriteError, normalize_secret_name};
use gobby_runtime::secrets::SecretStore;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{oneshot, watch};
use tokio_postgres::Row;
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::channel_credentials::{self as credentials, GivenSecret};
use super::providers::{EMPTY, UNRESOLVED, credential_keys};

/// The transaction lock key that every channel add and every channel update takes first.
pub const CHANNEL_CONFIG_LOCK: &str = "comms_channel_config";

const TAKEN: &str = "A channel with this name already exists";
const NAME_REQUIRED: &str = "Channel name is required";
const UNSUPPORTED: &str = "Unsupported channel type";
const SHARED_ON_ADD: &str =
    "Another channel uses the same stored secret. Choose a different channel name.";
const SHARED_ON_UPDATE: &str = "Another channel uses the same stored secret. Give this channel a \
                                new name in the same request.";

struct ConfigLock;

impl LockTarget for ConfigLock {
    fn priority(&self) -> i32 {
        0
    }

    fn keys(&self) -> Vec<String> {
        vec![CHANNEL_CONFIG_LOCK.to_owned()]
    }
}

/// What the owner works with.
pub struct NativeChannelParts {
    pub pool: Arc<Pool>,
    pub machine_id: Uuid,
    pub secrets: Arc<SecretStore>,
    pub runtime: ChannelRuntime,
}

pub struct NativeChannels(Arc<Owner>);

struct Owner {
    parts: NativeChannelParts,
    /// The locks of the adapter changes that are under way.
    turns: Mutex<HashMap<Turn, Weak<tokio::sync::Mutex<()>>>>,
    /// The channels whose adapter does not follow the stored row yet, each with the one
    /// recovery that may still apply it. Dropping the sender ends that recovery.
    behind: Mutex<HashMap<Uuid, oneshot::Sender<()>>>,
}

/// What an adapter change locks: its channel first, then one name at a time. Nothing that holds
/// a name waits for a channel, so no two changes wait for each other.
#[derive(PartialEq, Eq, Hash)]
enum Turn {
    Channel(Uuid),
    Name(String),
}

/// A stored channel with its times.
struct Stored {
    channel: ChannelConfig,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl Stored {
    fn read(row: &Row) -> Result<Self, Change> {
        Ok(Self {
            channel: channel(row)?,
            created_at: row.try_get("created_at").map_err(StoreError::from)?,
            updated_at: row.try_get("updated_at").map_err(StoreError::from)?,
        })
    }
}

/// Why a change's transaction rolled back.
#[derive(Debug)]
enum Change {
    Answer(ChannelError),
    Store(StoreError),
    Secret(SecretWriteError),
}

impl std::fmt::Display for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answer(_) => f.write_str("the channel change is refused"),
            Self::Store(error) => error.fmt(f),
            Self::Secret(error) => error.fmt(f),
        }
    }
}

impl From<StoreError> for Change {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<SecretWriteError> for Change {
    fn from(error: SecretWriteError) -> Self {
        Self::Secret(error)
    }
}

impl From<TransactionError> for Change {
    fn from(error: TransactionError) -> Self {
        Self::Store(error.into())
    }
}

impl From<ChannelError> for Change {
    fn from(error: ChannelError) -> Self {
        Self::Answer(error)
    }
}

impl From<Change> for ChannelError {
    fn from(error: Change) -> Self {
        match error {
            Change::Answer(answer) => answer,
            Change::Store(StoreError::Transaction(TransactionError::Server(error)))
                if error.code() == Some(&SqlState::UNIQUE_VIOLATION) =>
            {
                Self::Conflict(TAKEN.to_owned())
            }
            // These errors' own texts name no statement and no value.
            error => {
                tracing::warn!(%error, "a communications channel request failed");
                Self::Failed
            }
        }
    }
}

impl NativeChannels {
    pub fn new(parts: NativeChannelParts) -> Self {
        Self(Arc::new(Owner {
            parts,
            turns: Mutex::default(),
            behind: Mutex::default(),
        }))
    }

    /// Runs a whole change in its own task under one lease, so a caller that goes away leaves
    /// no stored channel without its adapter.
    async fn owned<T, W>(&self, work: impl FnOnce(Arc<Owner>) -> W) -> Result<T, ChannelError>
    where
        T: Send + 'static,
        W: Future<Output = Result<T, ChannelError>> + Send + 'static,
    {
        let pool = &self.0.parts.pool;
        let lease = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
        let work = work(Arc::clone(&self.0));
        tokio::spawn(lease.scope(work)).await.unwrap_or_else(|_| {
            tracing::error!("a channel change ended early; its outcome is unknown");
            Err(ChannelError::Failed)
        })
    }
}

impl CommsChannels for NativeChannels {
    fn list(&self) -> ChannelCall<'_, Vec<Map<String, Value>>> {
        Box::pin(async {
            let listed = self.0.stored(None).await?;
            Ok(listed.iter().map(|stored| self.0.answer(stored)).collect())
        })
    }

    fn add(&self, new: NewChannel, by: AddedBy) -> ChannelCall<'_, Map<String, Value>> {
        Box::pin(self.owned(move |owner| async move { owner.add(new, by).await }))
    }

    fn update(&self, id: Uuid, update: ChannelUpdate) -> ChannelCall<'_, Map<String, Value>> {
        Box::pin(self.owned(move |owner| async move { owner.update(id, update).await }))
    }

    fn remove(&self, channel: ChannelRef) -> ChannelCall<'_, ()> {
        Box::pin(self.owned(move |owner| async move { owner.remove(channel).await }))
    }

    fn set_project(&self, channel: String, project: String) -> ChannelCall<'_, Map<String, Value>> {
        Box::pin(
            self.owned(move |owner| async move { owner.set_project(&channel, &project).await }),
        )
    }

    fn status(&self, id: Uuid) -> ChannelCall<'_, Map<String, Value>> {
        Box::pin(async move {
            let stored = self.0.stored(Some(id)).await?.pop();
            let channel = stored.ok_or(ChannelError::NotFound)?.channel;
            let status = self.0.parts.runtime.channel_status(&channel.name).await;
            let mut status = status.map_err(Change::from)?;
            if status.contains_key("init_error") {
                let active = status.get("active") == Some(&Value::Bool(true));
                status.insert("init_error".into(), self.0.init_error(&channel, active));
            }
            Ok(status)
        })
    }
}

impl Owner {
    async fn add(
        self: &Arc<Self>,
        new: NewChannel,
        by: AddedBy,
    ) -> Result<Map<String, Value>, ChannelError> {
        if credential_keys(&new.channel_type).is_empty() {
            return Err(ChannelError::Refused(UNSUPPORTED.to_owned()));
        }
        let given = credentials::given(new.secrets)?;
        if by == AddedBy::Agent {
            credentials::refuse_references(&new.config, &given)?;
        }
        let mut channel = ChannelConfig {
            id: Uuid::new_v4(),
            channel_type: new.channel_type,
            name: new.name,
            enabled: true,
            config_json: new.config,
            webhook_secret: None,
        };
        credentials::refuse_mask(&channel)?;
        let names = credentials::refer(&mut channel, &given);
        if by == AddedBy::Agent {
            credentials::own_credentials_only(&channel, &names)?;
        }
        let result = self
            .parts
            .pool
            .transaction(Some(&ConfigLock), async |tx| {
                self.refuse_taken(tx, &channel).await?;
                self.store_secrets(tx, &channel, &given, &names, SHARED_ON_ADD)
                    .await?;
                let row = tx
                    .query_one(
                        &format!(
                            "INSERT INTO comms_channels \
                             (id, channel_type, name, enabled, config_json, webhook_secret) \
                             VALUES ($1, $2, $3, $4, $5, $6) \
                             RETURNING {CHANNEL_COLUMNS}, created_at, updated_at"
                        ),
                        &[
                            &channel.id,
                            &channel.channel_type,
                            &channel.name,
                            &channel.enabled,
                            &Value::Object(channel.config_json.clone()),
                            &channel.webhook_secret,
                        ],
                    )
                    .await?;
                Stored::read(&row)
            })
            .await;
        let stored = self.settle(&channel, result).await?;
        Ok(self.answer(&stored))
    }

    async fn update(
        self: &Arc<Self>,
        id: Uuid,
        update: ChannelUpdate,
    ) -> Result<Map<String, Value>, ChannelError> {
        let given = credentials::given(update.secrets)?;
        let current = self.stored(Some(id)).await?.pop();
        let current = current.ok_or(ChannelError::NotFound)?.channel;
        let result = self
            .parts
            .pool
            .transaction(Some(&ConfigLock), async |tx| {
                let before = locked(tx, "id = $1", &id).await?;
                let mut after = before.clone();
                if let Some(name) = &update.name {
                    let name = name.trim();
                    if name.is_empty() {
                        return Err(ChannelError::Refused(NAME_REQUIRED.to_owned()).into());
                    }
                    after.name = name.to_owned();
                    self.refuse_taken(tx, &after).await?;
                }
                if let Some(config) = update.config {
                    after.config_json = credentials::replaced(&before, config, &given)?;
                }
                after.enabled = update.enabled.unwrap_or(after.enabled);
                let names = credentials::refer(&mut after, &given);
                credentials::refuse_new_default(&before, &after)?;
                self.store_secrets(tx, &after, &given, &names, SHARED_ON_UPDATE)
                    .await?;
                if before.channel_type == "teams"
                    && super::providers::credential_keys("teams")
                        .iter()
                        .any(|key| before.config_json.get(*key) != after.config_json.get(*key))
                {
                    // Changing a reference can leave both secret rows untouched. Clear proof
                    // before releasing the channel lock so switching back cannot revive it.
                    tx.execute(
                        "DELETE FROM comms_teams_verified_routes WHERE channel_id = $1",
                        &[&id],
                    )
                    .await?;
                }
                let row = tx
                    .query_one(
                        &format!(
                            "UPDATE comms_channels SET name = $2, enabled = $3, config_json = $4, \
                             webhook_secret = $5, updated_at = now() WHERE id = $1 \
                             RETURNING {CHANNEL_COLUMNS}, created_at, updated_at"
                        ),
                        &[
                            &id,
                            &after.name,
                            &after.enabled,
                            &Value::Object(after.config_json.clone()),
                            &after.webhook_secret,
                        ],
                    )
                    .await?;
                Stored::read(&row)
            })
            .await;
        let stored = self.settle(&current, result).await?;
        Ok(self.answer(&stored))
    }

    /// Deletes the channel with its attachments, messages and identities, and only then ends
    /// its adapter. Its secrets stay, as in Python.
    async fn remove(self: &Arc<Self>, channel: ChannelRef) -> Result<(), ChannelError> {
        let listed = match &channel {
            ChannelRef::Id(id) => self.stored(Some(*id)).await?,
            ChannelRef::Name(_) => self.stored(None).await?,
        };
        let named = |stored: &Stored| match &channel {
            ChannelRef::Id(id) => stored.channel.id == *id,
            ChannelRef::Name(name) => stored.channel.name == *name,
        };
        let channel = listed.into_iter().find(named);
        let channel = channel.ok_or(ChannelError::NotFound)?.channel;
        let result = self
            .parts
            .pool
            .transaction(None, async |tx| {
                locked(tx, "id = $1", &channel.id).await?;
                for delete in [
                    "DELETE FROM comms_attachments WHERE message_id IN \
                     (SELECT id FROM comms_messages WHERE channel_id = $1)",
                    "DELETE FROM comms_messages WHERE channel_id = $1",
                    "DELETE FROM comms_identities WHERE channel_id = $1",
                    "DELETE FROM comms_channels WHERE id = $1",
                ] {
                    tx.execute(delete, &[&channel.id]).await?;
                }
                Ok(())
            })
            .await;
        self.settle(&channel, result).await
    }

    /// Changes only `responder.project_id`, so a change made in between is kept.
    async fn set_project(
        self: &Arc<Self>,
        name: &str,
        project: &str,
    ) -> Result<Map<String, Value>, ChannelError> {
        // Kept outside the transaction, because an uncertain commit loses its value.
        let mut changed = None;
        let result: Result<_, Change> = self
            .parts
            .pool
            .transaction(None, async |tx| {
                let channel = &*changed.insert(locked(tx, "name = $1", &name).await?);
                let row = tx
                    .query_opt(
                        "SELECT p.id, p.name, c.root_path FROM projects p \
                         LEFT JOIN project_checkouts c \
                           ON c.project_id = p.id AND c.machine_id = $3 \
                         WHERE p.deleted_at IS NULL AND (p.id = $1 OR p.name = $2) \
                         ORDER BY p.id = $1 DESC NULLS LAST LIMIT 1",
                        &[
                            &project.parse::<Uuid>().ok(),
                            &project,
                            &self.parts.machine_id,
                        ],
                    )
                    .await?;
                let Some(row) = row else {
                    let text = format!("Project '{project}' not found");
                    return Err(ChannelError::Refused(text).into());
                };
                let id: Uuid = row.try_get(0).map_err(StoreError::from)?;
                let found: String = row.try_get(1).map_err(StoreError::from)?;
                let root: Option<String> = row.try_get(2).map_err(StoreError::from)?;
                tx.execute(
                    "UPDATE comms_channels SET updated_at = now(), \
                     config_json = config_json || jsonb_build_object('responder', \
                       CASE WHEN jsonb_typeof(config_json -> 'responder') = 'object' \
                         THEN config_json -> 'responder' ELSE '{}'::jsonb END \
                       || jsonb_build_object('project_id', $2::text)) \
                     WHERE id = $1",
                    &[&channel.id, &id.to_string()],
                )
                .await?;
                Ok(Map::from_iter([
                    ("channel".to_owned(), json!(name)),
                    ("project_id".to_owned(), json!(id)),
                    ("project_name".to_owned(), json!(found)),
                    ("project_path".to_owned(), json!(root)),
                ]))
            })
            .await;
        match changed {
            Some(channel) => self.settle(&channel, result).await,
            None => result.map_err(ChannelError::from),
        }
    }

    /// Every stored channel, or only the one with `id`.
    async fn stored(&self, id: Option<Uuid>) -> Result<Vec<Stored>, Change> {
        let client = self.parts.pool.get().await.map_err(StoreError::from)?;
        let sql = format!(
            "SELECT {CHANNEL_COLUMNS}, created_at, updated_at FROM comms_channels \
             WHERE $1::uuid IS NULL OR id = $1"
        );
        let rows = client.query(&sql, &[&id]).await.map_err(StoreError::from)?;
        rows.iter().map(Stored::read).collect()
    }

    async fn refuse_taken(
        &self,
        tx: &Transaction<'_>,
        channel: &ChannelConfig,
    ) -> Result<(), Change> {
        let taken = "SELECT 1 FROM comms_channels WHERE name = $1 AND id <> $2";
        let taken = tx.query_opt(taken, &[&channel.name, &channel.id]).await?;
        taken.map_or(Ok(()), |_| {
            Err(ChannelError::Conflict(TAKEN.to_owned()).into())
        })
    }

    /// Stores the given secrets under `names`, unless another channel refers to one of them.
    async fn store_secrets(
        &self,
        tx: &Transaction<'_>,
        channel: &ChannelConfig,
        given: &[GivenSecret],
        names: &[String],
        shared: &str,
    ) -> Result<(), Change> {
        if names.is_empty() {
            return Ok(());
        }
        let normalized: HashSet<String> = names
            .iter()
            .map(|name| normalize_secret_name(name))
            .collect();
        let others = format!("SELECT {CHANNEL_COLUMNS} FROM comms_channels WHERE id <> $1");
        for row in tx.query(&others, &[&channel.id]).await? {
            if credentials::uses_any(&self::channel(&row)?, &normalized) {
                return Err(ChannelError::Conflict(shared.to_owned()).into());
            }
        }
        for (secret, name) in given.iter().zip(names) {
            let description = format!(
                "{} channel '{}': {}",
                channel.channel_type, channel.name, secret.key
            );
            secret_write::set(
                tx,
                &self.parts.secrets,
                name,
                &secret.value,
                "integration",
                Some(&description),
            )
            .await?;
        }
        Ok(())
    }

    /// Brings the channel's adapter in line with a change that committed, or that may have.
    async fn settle<T>(
        self: &Arc<Self>,
        channel: &ChannelConfig,
        result: Result<T, Change>,
    ) -> Result<T, ChannelError> {
        let uncertain = matches!(
            result,
            Err(Change::Store(StoreError::Transaction(
                TransactionError::IndeterminateCommit(_)
                    | TransactionError::IndeterminateCommitTimeout
            )))
        );
        if result.is_err() && !uncertain {
            return result.map_err(ChannelError::from);
        }
        let applied = self.apply_stored(channel).await;
        let value = result.map_err(ChannelError::from)?;
        applied?;
        Ok(value)
    }

    /// Applies the stored row of the channel. When the store fails, a recovery applies it later,
    /// under the lease that the change began with.
    async fn apply_stored(self: &Arc<Self>, channel: &ChannelConfig) -> Result<(), Change> {
        let stops = self.parts.runtime.stops();
        let turn = self.turn(Turn::Channel(channel.id));
        let _held = turn.lock().await;
        let applied = self.connect_stored(channel, &stops).await;
        self.behind().remove(&channel.id);
        if applied.is_err()
            && self.same_lease().is_ok()
            && let Some(lease) = FenceCapture::current_for(&self.parts.pool)
            && let Some(policy) = self.parts.runtime.retry_policy()
        {
            let (recovery, superseded) = oneshot::channel();
            self.behind().insert(channel.id, recovery);
            let work = Arc::clone(self).recover(channel.clone(), policy, stops, superseded);
            tokio::spawn(lease.scope(work));
        }
        applied
    }

    /// Applies the stored row with the runtime's backoff until that works, a newer change took
    /// over, the lease of the change ended or the runtime stopped.
    async fn recover(
        self: Arc<Self>,
        channel: ChannelConfig,
        policy: RetryPolicy,
        mut stops: watch::Receiver<u64>,
        mut superseded: oneshot::Receiver<()>,
    ) {
        let mut delay = policy.base;
        loop {
            let turn = self.turn(Turn::Channel(channel.id));
            let next = async {
                tokio::time::sleep(delay).await;
                turn.lock_owned().await
            };
            let _held = tokio::select! {
                biased;
                _ = stops.changed() => break,
                _ = &mut superseded => return,
                held = next => held,
            };
            if self.same_lease().is_err() {
                break;
            }
            match self.connect_stored(&channel, &stops).await {
                Ok(()) => break,
                Err(error) => {
                    tracing::warn!(%error, "a channel still cannot follow its stored row");
                }
            }
            delay = policy.next_delay(delay);
        }
        let mut behind = self.behind();
        // Closed means that a newer change took this entry away and may have put its own there.
        if superseded.try_recv() == Err(TryRecvError::Empty) {
            behind.remove(&channel.id);
        }
    }

    fn behind(&self) -> MutexGuard<'_, HashMap<Uuid, oneshot::Sender<()>>> {
        self.behind.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends every adapter of the channel and connects the one its stored row now asks for. The
    /// caller holds the channel's turn. A stop since `stops` was taken ended them all, and the
    /// next start reads the rows itself, so nothing is left to do then.
    async fn connect_stored(
        &self,
        channel: &ChannelConfig,
        stops: &watch::Receiver<u64>,
    ) -> Result<(), Change> {
        // The runtime asks this under the lock that a stop needs too, so no stop falls between
        // the answer and the effect, and waiting for that lock cannot outlive the lease.
        let allowed = || !stops.has_changed().unwrap_or(true) && self.same_lease().is_ok();
        let mut stopping = stops.clone();
        let mut wanted = self.wanted(channel.id).await?;
        let runtime = &self.parts.runtime;
        if !runtime
            .deactivate_while(&channel.name, Some(channel), &allowed)
            .await
        {
            self.same_lease()?;
            return Ok(());
        }
        // The channel may have lost its name to another one by now. Whoever takes the name after
        // this read waits for the name's turn, and so connects last.
        while let Some(before) = wanted {
            let named = self.turn(Turn::Name(before.name.clone()));
            let _named = tokio::select! {
                biased;
                _ = stopping.changed() => break,
                held = named.lock() => held,
            };
            wanted = self.wanted(channel.id).await?;
            if let Some(current) = wanted.as_ref().filter(|now| now.name == before.name) {
                runtime.activate_or_retry_while(current, &allowed).await;
                break;
            }
        }
        Ok(())
    }

    /// The stored channel when it is to have an adapter. The dropped chat type has no
    /// credentials and stays inert. Fails when the lease ended before the row was read.
    async fn wanted(&self, id: Uuid) -> Result<Option<ChannelConfig>, Change> {
        let stored = self.stored(Some(id)).await?.pop();
        self.same_lease()?;
        let stored = stored.map(|stored| stored.channel);
        Ok(stored
            .filter(|stored| stored.enabled && !credential_keys(&stored.channel_type).is_empty()))
    }

    /// Whether the daemon still holds the very lease that this change began with, if it had one.
    fn same_lease(&self) -> Result<(), StoreError> {
        let pool = &self.parts.pool;
        match FenceCapture::current_for(pool).filter(|lease| lease.is_armed_for(pool)) {
            Some(lease) if !lease.same_authority(&pool.capture_fence()) => {
                Err(TransactionError::Stale(StaleAuthority::revoked()).into())
            }
            _ => Ok(()),
        }
    }

    fn turn(&self, of: Turn) -> Arc<tokio::sync::Mutex<()>> {
        let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        turns.retain(|_, turn| turn.strong_count() > 0);
        if let Some(turn) = turns.get(&of).and_then(Weak::upgrade) {
            return turn;
        }
        let turn = Arc::default();
        turns.insert(of, Arc::downgrade(&turn));
        turn
    }

    /// Python's `channel_to_dict`. An adapter counts only when it is this channel's own.
    fn answer(&self, stored: &Stored) -> Map<String, Value> {
        let (channel, runtime) = (&stored.channel, &self.parts.runtime);
        let active = runtime.active_channel(&channel.name);
        let active = active.is_some_and(|active| active.config.id == channel.id);
        let mut answer = runtime.runtime_fields(&channel.name);
        answer.extend([
            ("id".to_owned(), json!(channel.id)),
            ("channel_type".to_owned(), json!(channel.channel_type)),
            ("name".to_owned(), json!(channel.name)),
            ("enabled".to_owned(), json!(channel.enabled)),
            (
                "config_json".to_owned(),
                Value::Object(credentials::masked(channel)),
            ),
            (
                "created_at".to_owned(),
                json!(python_isoformat(&stored.created_at)),
            ),
            (
                "updated_at".to_owned(),
                json!(python_isoformat(&stored.updated_at)),
            ),
            ("active".to_owned(), json!(active)),
            ("init_error".to_owned(), self.init_error(channel, active)),
        ]);
        answer
    }

    /// The class of the channel's last failure. The runtime's own text can carry a platform's
    /// answer, so it stays here.
    fn init_error(&self, channel: &ChannelConfig, active: bool) -> Value {
        let failure = self.parts.runtime.init_failure(&channel.name, channel.id);
        match failure.filter(|_| !active) {
            None => Value::Null,
            Some(failure) if [UNRESOLVED, EMPTY].contains(&failure.detail.as_str()) => {
                "credentials".into()
            }
            Some(failure) => failure.kind.as_str().into(),
        }
    }
}

/// The channel that `condition` finds, its row locked until the transaction ends.
async fn locked(
    tx: &Transaction<'_>,
    condition: &str,
    value: &(dyn tokio_postgres::types::ToSql + Sync),
) -> Result<ChannelConfig, Change> {
    let sql = format!("SELECT {CHANNEL_COLUMNS} FROM comms_channels WHERE {condition} FOR UPDATE");
    let row = tx.query_opt(&sql, &[value]).await?;
    Ok(channel(&row.ok_or(ChannelError::NotFound)?)?)
}
