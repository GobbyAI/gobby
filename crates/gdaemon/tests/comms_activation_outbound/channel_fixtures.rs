//! An isolated hub, the real channel owner and runtime, and a scripted platform.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::attachments::{
    BindingComms, BindingSession, ConversationBindings, TranscriptPoint,
};
use gobby_comms::channels::{ChannelTools, channel_router};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::{InboundSink, PollingManager, SinkError};
use gobby_comms::runtime::{ActiveChannels, AdapterFactory, ChannelRuntime, RetryPolicy};
use gobby_comms::store::StoreError;
use gobby_core::admission::Admission;
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres_pool::{Pool, PoolSettings, PooledClient};
use gobby_core::route_family::BoxFut;
use gobby_daemon::comms_activation::channel_owner::{
    CHANNEL_CONFIG_LOCK, NativeChannelParts, NativeChannels,
};
use gobby_daemon::comms_activation::operator_directory::NativeOperatorDirectory;
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::RunDatabase;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tower_service::Service;
use uuid::Uuid;

use super::fixtures::WAIT;
use super::send_http::operator;
use super::send_tools::{call, seat};

pub(super) const CHANNELS: &str = "/api/comms/channels";
/// Text that no answer may contain: every scripted failure and every plain secret carries it.
pub(super) const PRIVATE: &str = "synthetic-private-marker";
/// A failure text with a synthetic secret in it, and what an answer shows of it.
pub(super) const FAILURE_SECRET: &str = "SECRET-token";
pub(super) const RAW_FAILURE: &str =
    "401 from https://api.telegram.org/bot123456:SECRET-token/getMe";
pub(super) const REDACTED_FAILURE: &str = "401 from https://api.telegram.org/bot<redacted>/getMe";

type Hold = (Arc<Notify>, Arc<Notify>);

/// What the platform saw, in order.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Seen {
    Connect(ChannelConfig),
    Disconnect(Uuid),
}

#[derive(Default)]
pub(super) struct Platform {
    seen: Mutex<Vec<Seen>>,
    failures: Mutex<HashMap<String, AdapterError>>,
    holds: Mutex<HashMap<String, Hold>>,
    endings: Mutex<HashMap<Uuid, Hold>>,
}

impl Platform {
    /// Fails the next connect of the channel named `name`.
    pub(super) fn fail(&self, name: &str, error: AdapterError) {
        self.failures.lock().unwrap().insert(name.into(), error);
    }

    /// Stops the next connect of the channel named `name`: the first handle says it arrived,
    /// the second lets it go on.
    pub(super) fn hold(&self, name: &str) -> Hold {
        let hold = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        self.holds.lock().unwrap().insert(name.into(), hold.clone());
        hold
    }

    /// [`Self::hold`] for the next disconnect of the channel `id`, which keeps the runtime's
    /// transition lock until it goes on.
    pub(super) fn hold_disconnect(&self, id: Uuid) -> Hold {
        let hold = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        self.endings.lock().unwrap().insert(id, hold.clone());
        hold
    }

    pub(super) fn drain(&self) -> Vec<Seen> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }

    /// The configuration of the last connect of `id`.
    pub(super) fn connected(&self, id: Uuid) -> Option<ChannelConfig> {
        let seen = self.seen.lock().unwrap();
        seen.iter().rev().find_map(|seen| match seen {
            Seen::Connect(channel) if channel.id == id => Some(channel.clone()),
            _ => None,
        })
    }
}

struct Factory(Arc<Platform>);

impl AdapterFactory for Factory {
    fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>> {
        let known = ["slack", "teams", "sms", "discord", "telegram", "email"];
        known.contains(&channel_type).then(|| {
            Arc::new(Adapter {
                platform: self.0.clone(),
                channel: Mutex::default(),
            }) as Arc<dyn ChannelAdapter>
        })
    }
}

struct Adapter {
    platform: Arc<Platform>,
    channel: Mutex<Option<Uuid>>,
}

impl ChannelAdapter for Adapter {
    fn supports_webhooks(&self) -> bool {
        true
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        _: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            *self.channel.lock().unwrap() = Some(channel.id);
            let seen = Seen::Connect(channel.clone());
            self.platform.seen.lock().unwrap().push(seen);
            let hold = self.platform.holds.lock().unwrap().remove(&channel.name);
            if let Some((entered, resume)) = hold {
                entered.notify_one();
                resume.notified().await;
            }
            let failure = self.platform.failures.lock().unwrap().remove(&channel.name);
            failure.map_or(Ok(()), Err)
        })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async move {
            let id = *self.channel.lock().unwrap();
            if let Some(id) = id {
                let seen = Seen::Disconnect(id);
                self.platform.seen.lock().unwrap().push(seen);
                let hold = self.platform.endings.lock().unwrap().remove(&id);
                if let Some((entered, resume)) = hold {
                    entered.notify_one();
                    resume.notified().await;
                }
            }
            Ok(())
        })
    }

    fn inbound<'a>(&'a self, _: InboundDelivery<'a>) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn acknowledge<'a>(&'a self, _: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, _: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn send_attachment<'a>(
        &'a self,
        _: &'a OutboundMessage,
        _: &'a OutboundAttachment,
        _: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn fetch_attachment<'a>(
        &'a self,
        _: &'a InboundAttachment,
        _: &'a Path,
        _: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}

struct Unused;

impl SecretLookup for Unused {
    fn resolve(&self, _: &str) -> Option<String> {
        None
    }
}

impl InboundSink for Unused {
    fn handle_inbound<'a>(
        &'a self,
        _: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async { Ok(messages) })
    }

    fn idle<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Channel administration never reads a conversation binding.
impl BindingComms for Unused {
    fn active_channel<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        unreachable!("binding lookup")
    }

    fn stored_channel_by_name<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        unreachable!("binding lookup")
    }

    fn channel(&self, _: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        unreachable!("binding lookup")
    }

    fn session(&self, _: Uuid) -> BoxFut<'_, Result<Option<BindingSession>, StoreError>> {
        unreachable!("binding lookup")
    }

    fn set_telegram_agent_target<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: Option<Uuid>,
        _: Option<TranscriptPoint>,
        _: &'a [Uuid],
    ) -> BoxFut<'a, Result<(), StoreError>> {
        unreachable!("binding write")
    }

    fn store_telegram_agent_start<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: Uuid,
        _: TranscriptPoint,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        unreachable!("binding write")
    }

    fn cancel_transcript_messages(&self, _: Uuid) -> BoxFut<'_, Result<(), StoreError>> {
        unreachable!("binding write")
    }

    fn transcript_point<'a>(&'a self, _: &'a str) -> BoxFut<'a, Option<TranscriptPoint>> {
        unreachable!("binding lookup")
    }
}

pub(super) struct ChannelRig {
    pub(super) pool: Arc<Pool>,
    pub(super) platform: Arc<Platform>,
    pub(super) runtime: ChannelRuntime,
    pub(super) router: Router,
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) secrets: Arc<SecretStore>,
    pub(super) machine: Uuid,
    pub(super) project: Uuid,
    /// A session whose installed definition may administer channels.
    pub(super) admin: Uuid,
    _home: tempfile::TempDir,
    database: RunDatabase,
}

impl ChannelRig {
    pub(super) async fn open() -> Result<Self> {
        Self::retrying(RetryPolicy::default().base).await
    }

    /// A channel that the platform could not serve is tried again after `base`.
    pub(super) async fn retrying(base: Duration) -> Result<Self> {
        let database = crate::fixture_database::ready_database().context("isolated A8 hub")?;
        let url = database.url().to_owned();
        Self::through(database, &url, base).await
    }

    /// The daemon's pool reaches `database` at `url`.
    pub(super) async fn through(database: RunDatabase, url: &str, base: Duration) -> Result<Self> {
        let pool = Arc::new(Pool::build(
            url,
            PoolSettings {
                max_size: 8,
                application_name: "gobby-gdaemon-comms-channels-test".into(),
                acquire_timeout: WAIT,
            },
        )?);
        let [owner, machine, project] = std::array::from_fn(|_| Uuid::new_v4());
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{owner}', '{owner}@fixture.test', 'Fixture', 'x'); \
                 INSERT INTO machines (id, hostname, owner_user_id) \
                 VALUES ('{machine}', '{machine}', '{owner}'); \
                 INSERT INTO projects (id, name) VALUES ('{project}', 'channels-{project}');"
            ))
            .await?;
        let home = tempfile::tempdir()?;
        let secrets = Arc::new(SecretStore::new(pool.clone(), home.path().to_owned()));
        let platform = Arc::new(Platform::default());
        let policy = RetryPolicy {
            base,
            ..RetryPolicy::default()
        };
        let runtime = ChannelRuntime::new(
            pool.clone(),
            Arc::new(Factory(platform.clone())),
            Arc::new(Unused),
            policy,
            Arc::new(PollingManager::new(
                Arc::new(Unused),
                Duration::from_secs(30),
                policy,
            )),
        );
        let owner = Arc::new(NativeChannels::new(NativeChannelParts {
            pool: pool.clone(),
            machine_id: machine,
            secrets: secrets.clone(),
            runtime: runtime.clone(),
        }));
        let directory = NativeOperatorDirectory::new(
            pool.clone(),
            Arc::new(runtime.clone()),
            Arc::new(ConversationBindings::new(Arc::new(Unused))),
        );
        let family = ChannelTools::new(owner.clone(), Arc::new(directory));
        let mut rig = Self {
            tools: Arc::new(ToolRegistry::new(vec![Box::new(family)])?),
            router: channel_router(owner),
            pool,
            platform,
            runtime,
            secrets,
            machine,
            project,
            admin: Uuid::nil(),
            _home: home,
            database,
        };
        rig.admin = rig
            .caller(Some((true, json!({"communications_admin": true}))))
            .await?;
        Ok(rig)
    }

    /// A session, with an installed definition of its own when `definition` gives its enabled
    /// flag and the fields it adds.
    pub(super) async fn caller(&self, definition: Option<(bool, Value)>) -> Result<Uuid> {
        let session = Uuid::new_v4();
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) \
                 VALUES ($1, $1::uuid::text, $2, 'comms', $3, 'active')",
                &[&session, &self.machine, &self.project],
            )
            .await?;
        let Some((enabled, fields)) = definition else {
            return Ok(session);
        };
        let name = format!("synthetic-{session}");
        let mut body = json!({
            "capabilities": [], "surfaces": [], "workflows": {"rule_selectors": {}}
        });
        for (key, value) in fields.as_object().context("definition fields")? {
            body[key] = value.clone();
        }
        client
            .execute(
                "INSERT INTO agent_definitions \
                 (id, name, project_id, enabled, definition_json, source) \
                 VALUES ($1, $2, $3, $4, $5, 'custom')",
                &[&Uuid::new_v4(), &name, &self.project, &enabled, &body],
            )
            .await?;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&session, &json!({"_agent_type": name})],
            )
            .await?;
        Ok(session)
    }

    /// Stores an enabled channel directly, without its adapter.
    pub(super) async fn stored(
        &self,
        name: &str,
        channel_type: &str,
        config: Value,
    ) -> Result<ChannelConfig> {
        let Value::Object(config_json) = config else {
            bail!("channel config must be a JSON object");
        };
        let channel = ChannelConfig {
            id: Uuid::new_v4(),
            name: name.into(),
            channel_type: channel_type.into(),
            enabled: true,
            config_json,
            webhook_secret: None,
        };
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
                 VALUES ($1, $2, $3, true, $4)",
                &[
                    &channel.id,
                    &channel.channel_type,
                    &channel.name,
                    &Value::Object(channel.config_json.clone()),
                ],
            )
            .await?;
        Ok(channel)
    }

    /// Stores a channel and connects its adapter; the platform forgets that connect.
    pub(super) async fn active(
        &self,
        name: &str,
        channel_type: &str,
        config: Value,
    ) -> Result<ChannelConfig> {
        let channel = self.stored(name, channel_type, config).await?;
        self.runtime.activate(&channel).await?;
        self.platform.drain();
        Ok(channel)
    }

    pub(super) async fn set_secret(&self, name: &str, value: &str) -> Result<()> {
        self.secrets
            .set_in(name, value, "integration", None, None)
            .await?;
        Ok(())
    }

    /// The stored row, or null.
    pub(super) async fn row(&self, id: Uuid) -> Result<Value> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT to_jsonb(c) FROM comms_channels c WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok(row.map_or(Value::Null, |row| row.get(0)))
    }

    /// The stored rows of every channel and the name and ciphertext of every secret.
    pub(super) async fn everything(&self) -> Result<Value> {
        let client = self.pool.get().await?;
        let row = client
            .query_one(
                "SELECT jsonb_build_array(\
                   (SELECT jsonb_agg(to_jsonb(c) ORDER BY c.id) FROM comms_channels c), \
                   (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.name) FROM secrets s))",
                &[],
            )
            .await?;
        Ok(row.get(0))
    }

    /// The channel row named `name`; exactly one must exist.
    pub(super) async fn named(&self, name: &str) -> Result<Value> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT to_jsonb(c) FROM comms_channels c WHERE name = $1",
                &[&name],
            )
            .await?;
        Ok(row
            .with_context(|| format!("no channel is stored as {name}"))?
            .get(0))
    }

    /// The value the stored `$secret:` reference under `key` leads to.
    pub(super) async fn resolved(&self, row: &Value, key: &str) -> Result<Option<String>> {
        let reference = match key {
            "webhook_secret" => &row["webhook_secret"],
            _ => &row["config_json"][key],
        };
        let name = reference
            .as_str()
            .and_then(|text| text.strip_prefix("$secret:"))
            .with_context(|| format!("{key} is not a stored reference"))?;
        Ok(self.secrets.secret(name).await?)
    }

    pub(super) async fn tool(&self, session: Uuid, name: &str, arguments: Value) -> Result<Value> {
        call(&self.tools, name, seat(session), arguments).await
    }

    /// One request of an operator.
    pub(super) async fn ask(
        &self,
        method: Method,
        path: &str,
        body: Value,
    ) -> Result<(StatusCode, Value)> {
        ask(&self.router, operator(), method, path, body).await
    }

    pub(super) async fn put(
        &self,
        channel: &ChannelConfig,
        body: Value,
    ) -> Result<(StatusCode, Value)> {
        self.ask(Method::PUT, &path(channel), body).await
    }

    /// The id and name of each active adapter, by name.
    pub(super) fn adapters(&self) -> Vec<(String, Uuid)> {
        let mut active: Vec<_> = self
            .runtime
            .active_channels()
            .into_iter()
            .map(|active| (active.config.name, active.config.id))
            .collect();
        active.sort();
        active
    }

    /// Holds the shared lock of every channel change until the client commits.
    pub(super) async fn hold_changes(&self) -> Result<PooledClient> {
        let holder = self.pool.get().await?;
        holder
            .batch_execute(&format!(
                "BEGIN; SELECT pg_advisory_xact_lock(hashtext('{CHANNEL_CONFIG_LOCK}'))"
            ))
            .await?;
        Ok(holder)
    }

    /// Waits until `count` backends of this database wait for a lock. The pool's role may not
    /// read their wait events.
    pub(super) async fn waiting(&self, count: i64) -> Result<()> {
        let client = self.pool.get().await?;
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let waiting: i64 = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
                    &[],
                )
                .await?
                .get(0);
            if waiting >= count {
                return Ok(());
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "{waiting} of {count} changes wait for the lock"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(super) async fn execute(&self, sql: &str) -> Result<()> {
        Ok(self.pool.get().await?.batch_execute(sql).await?)
    }

    /// A schema change, which the pool's own role may not make.
    pub(super) async fn change_schema(&self, sql: &'static str) -> Result<()> {
        let url = self.database.url().to_owned();
        tokio::task::spawn_blocking(move || {
            let mut client = gobby_core::postgres::connect_readwrite_without_grant(&url)?;
            client.batch_execute(sql)?;
            Ok(())
        })
        .await?
    }
}

pub(super) fn path(channel: &ChannelConfig) -> String {
    format!("{CHANNELS}/{}", channel.id)
}

/// One request. An answer without a JSON body reads as null.
pub(super) async fn ask(
    router: &Router,
    caller: Admission,
    method: Method,
    path: &str,
    body: Value,
) -> Result<(StatusCode, Value)> {
    let bytes = match &body {
        Value::Null => Vec::new(),
        body => serde_json::to_vec(body)?,
    };
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(bytes))?;
    request.extensions_mut().insert(caller);
    let response = router.clone().as_service().call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or_default()))
}

/// The answer Python's `channel_to_dict` gives for a stored row that is active, or that failed
/// with `init_error`. The stored timestamps are compared as instants by [`same_channel`].
pub(super) fn answered(row: &Value, active: bool, init_error: Value) -> Value {
    let mut fields: Map<String, Value> = row.as_object().cloned().unwrap_or_default();
    fields.remove("webhook_secret");
    fields.extend([
        ("active".into(), active.into()),
        ("init_error".into(), init_error),
        ("retry_pending".into(), false.into()),
        ("retry_attempts".into(), 0.into()),
        ("next_retry_at".into(), Value::Null),
    ]);
    Value::Object(fields)
}

/// Compares a channel answer with the expected one, its timestamps as instants.
pub(super) fn same_channel(answer: &Value, expected: &Value) -> Result<()> {
    let (mut answer, mut expected) = (answer.clone(), expected.clone());
    for key in ["created_at", "updated_at"] {
        let instant = |value: &Value| -> Result<_> {
            let text = value[key].as_str().with_context(|| format!("no {key}"))?;
            Ok(chrono::DateTime::parse_from_rfc3339(text)?)
        };
        ensure!(
            instant(&answer)? == instant(&expected)?,
            "{key} differs: {} and {}",
            answer[key],
            expected[key]
        );
        answer[key].take();
        expected[key].take();
    }
    ensure!(answer == expected, "expected {expected}, got {answer}");
    Ok(())
}

/// The names of the secrets in an [`ChannelRig::everything`] snapshot.
pub(super) fn secret_names(everything: &Value) -> HashSet<String> {
    let rows = everything[1].as_array();
    let names = rows.into_iter().flatten().map(|row| row["name"].as_str());
    names.flatten().map(str::to_owned).collect()
}
