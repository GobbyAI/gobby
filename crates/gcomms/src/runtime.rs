//! The native channel runtime: which channel's adapter is connected, why one failed to
//! connect, and its activation retry. It ports the runtime state of Python's
//! `AdapterLifecycleOperations` (`src/gobby/communications/lifecycle.py:49-416, 570-603`) and
//! the runtime half of `channel_to_dict` (`src/gobby/communications/manager.py:885-892`).
//!
//! Python's manager owns every live connection until COMMS-2 activates, so nothing starts
//! this runtime yet. `is_polling` reads the [`PollingManager`], which a deactivation or stop
//! halts for the channel, as Python's does. Adapter rate limits feed the shared send limiter.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::adapter::{AdapterError, ChannelAdapter, SecretLookup};
use crate::model::{ChannelConfig, python_isoformat};
use crate::polling::{InboundSink, PollingManager};
use crate::rate_limiter::TokenBucketRateLimiter;
use crate::store::{self, StoreError};

mod failure;
mod retire;

pub(crate) use failure::python_repr;
pub use failure::{FailureKind, InitFailure};
use failure::{activation_detail, activation_kind, activation_transient, store_outage};
pub use retire::{Admission, Gate, gateway_scope};
use retire::{Outcome, Retirement, retire, retire_all, settled};

/// The longest stored `init_error`, in characters (`lifecycle.py:157`).
pub const INIT_ERROR_MAX_CHARS: usize = 512;

/// The dropped `gobby_chat` type: its rows stay inert and the runtime never activates them.
const GOBBY_CHAT: &str = "gobby_chat";

/// Builds the adapter for a channel type (Python's adapter registry).
pub trait AdapterFactory: Send + Sync {
    /// A new adapter, or `None` when no adapter serves `channel_type`.
    fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>>;

    /// Stored credential names required by this channel's adapter. Values are never supplied here.
    fn credential_names<'a>(&self, _channel: &'a ChannelConfig) -> Vec<&'a str> {
        Vec::new()
    }

    /// The trusted local webhook base for this activation, if one is configured.
    fn webhook_base_url(&self) -> String {
        String::new()
    }

    /// Prepare credentials and connect the selected instance before publication.
    fn connect<'a>(
        &'a self,
        adapter: &'a dyn ChannelAdapter,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> crate::adapter::AdapterCall<'a, ()> {
        adapter.connect(channel, secrets)
    }

    /// Runs after the channel is published and before its poll starts, without the
    /// transition lock (Python's target restore in `lifecycle.py:376-385`).
    fn published<'a>(&'a self, _channel: &'a ChannelConfig) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    /// The job for this exact connected adapter, run while its generation is published.
    /// `gate` is that generation's admission gate.
    fn runner(
        &self,
        _adapter: &Arc<dyn ChannelAdapter>,
        _channel: &ChannelConfig,
        _gate: &Arc<Gate>,
    ) -> Option<BoxFut<'static, ()>> {
        None
    }

    /// The factory's sink for runner-delivered writes, bound once at composition. The
    /// default binds nothing.
    fn bind_sink(&self, _sink: Arc<dyn InboundSink>) -> Result<(), AdapterError> {
        Ok(())
    }
}

/// The activation retry's backoff (`src/gobby/communications/polling.py:19-20`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub base: Duration,
    pub max: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(5),
            max: Duration::from_secs(300),
        }
    }
}

impl RetryPolicy {
    /// The wait after one that failed: doubled, up to the cap.
    pub fn next_delay(&self, delay: Duration) -> Duration {
        delay.saturating_mul(2).min(self.max)
    }
}

/// Why a channel did not activate.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActivationError {
    /// No adapter serves the channel's type. The text is Python's, with its `repr` quoting.
    #[error("No adapter registered for channel type {}", python_repr(.0))]
    NoAdapter(String),
    /// The adapter did not connect.
    #[error(transparent)]
    Adapter(#[from] AdapterError),
    /// The channel was deactivated, replaced or stopped while it connected.
    #[error("channel activation superseded")]
    Superseded,
}

/// A connected channel, its job and its generation's admission gate.
struct Active {
    channel: ChannelConfig,
    adapter: Arc<dyn ChannelAdapter>,
    job: Option<JoinHandle<()>>,
    gate: Arc<Gate>,
}

/// A pending activation retry (Python's `_InitRetry` and its task).
struct Retry {
    id: u64,
    channel_id: Uuid,
    /// The channel's generation it was scheduled in; once that rises, the retry only ends.
    generation: u64,
    attempts: u32,
    next_retry_at: DateTime<Utc>,
    /// Wakes the retry from its backoff sleep when it is cancelled.
    cancel: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Retry {
    /// End the retry and wait for it, so an adapter it is connecting is shut down
    /// (Python's `_cancel_retry`, whose cancelled `init_adapter` awaits `shutdown`). The
    /// caller has already superseded the channel's generation or set `stopping`.
    async fn drain(self) {
        self.cancel.notify_one();
        // A panicked retry has nothing left to shut down.
        drop(self.task.await);
    }
}

#[derive(Default)]
struct State {
    stopping: bool,
    active: HashMap<String, Active>,
    /// Why the channel with this ID last failed to activate under the name.
    init_errors: HashMap<String, InitFailure>,
    generations: HashMap<Uuid, u64>,
    selected: HashMap<String, Uuid>,
    connecting: HashMap<String, (Uuid, u64)>,
    retries: HashMap<String, Retry>,
    /// Retries whose place under the name another retry took, each kept until its task ends
    /// so that a deactivation or stop still drains it.
    replaced_retries: Vec<(String, Retry)>,
    next_retry_id: u64,
    next_connect_id: u64,
    /// Retired generations per name, each kept until a section observes it `Done`.
    retiring: HashMap<String, Vec<Retirement>>,
    next_retirement: u64,
}

impl State {
    fn generation(&self, channel_id: Uuid) -> u64 {
        self.generations.get(&channel_id).copied().unwrap_or(0)
    }

    /// Whether retry `id` still owns the channel's retry: no stop, deactivation or
    /// replacement has overtaken it (Python's cancelled retry task).
    fn retry_live(&self, name: &str, channel_id: Uuid, generation: u64, id: u64) -> bool {
        !self.stopping
            && self.generation(channel_id) == generation
            && self.selected.get(name) == Some(&channel_id)
            && self.retries.get(name).is_some_and(|retry| retry.id == id)
    }

    fn record_init_failure(&mut self, name: &str, failure: InitFailure) {
        self.init_errors.insert(name.to_owned(), failure);
    }
}

struct Inner {
    pool: Arc<Pool>,
    limiter: Arc<TokenBucketRateLimiter>,
    factory: Arc<dyn AdapterFactory>,
    secrets: Arc<dyn SecretLookup>,
    policy: RetryPolicy,
    polling: Arc<PollingManager>,
    /// Serialize publication and retirement; connecting adapters do not hold this lock.
    transition: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    /// Counts the stops.
    stops: watch::Sender<u64>,
}

/// A connected channel: its configuration at activation and its adapter.
#[derive(Clone)]
pub struct ActiveChannel {
    pub config: ChannelConfig,
    pub adapter: Arc<dyn ChannelAdapter>,
}

/// Finds connected channels by name (Python's `_adapters` and `_channel_by_name`).
pub trait ActiveChannels: Send + Sync {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel>;
    fn active_channels(&self) -> Vec<ActiveChannel>;
}

/// The channels' adapter connections and their runtime state. Clones share one runtime.
#[derive(Clone)]
pub struct ChannelRuntime {
    inner: Arc<Inner>,
}

struct ConnectAttempt<'a> {
    runtime: &'a ChannelRuntime,
    name: &'a str,
    key: (Uuid, u64),
}

impl Drop for ConnectAttempt<'_> {
    fn drop(&mut self) {
        let mut state = self.runtime.state();
        if state.connecting.get(self.name) == Some(&self.key) {
            state.connecting.remove(self.name);
        }
    }
}

/// A connected, unpublished adapter with its unspawned job and open gate. Dropped while armed,
/// it retires the adapter (its job never ran) and leaves its barrier under the name.
struct Connected<'a> {
    runtime: &'a ChannelRuntime,
    name: &'a str,
    handle: Handle,
    active: Option<Active>,
    runner: Option<BoxFut<'static, ()>>,
}

impl Connected<'_> {
    fn retire(&mut self) -> Option<watch::Receiver<Outcome>> {
        drop(self.runner.take());
        let (active, runtime) = (self.active.take()?, self.runtime);
        Some(retire(
            &mut runtime.state(),
            &self.handle,
            self.name,
            active,
        ))
    }
}

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        drop(self.retire());
    }
}

/// A channel published but not yet polling. Dropped while armed (a dropped caller or a
/// panic in the hook), it retires its own entry through the common retirement.
struct Published<'a> {
    runtime: &'a ChannelRuntime,
    name: &'a str,
    handle: Handle,
    adapter: Option<Arc<dyn ChannelAdapter>>,
}

impl Published<'_> {
    /// Retires the active entry only while it is still this adapter; disarms either way.
    fn retire(&mut self, state: &mut State) -> Option<watch::Receiver<Outcome>> {
        let adapter = self.adapter.take()?;
        let ours = |active: &Active| Arc::ptr_eq(&active.adapter, &adapter);
        state
            .active
            .get(self.name)
            .is_some_and(ours)
            .then_some(())?;
        let active = state.active.remove(self.name)?;
        Some(retire(state, &self.handle, self.name, active))
    }
}

impl Drop for Published<'_> {
    fn drop(&mut self) {
        let runtime = self.runtime;
        drop(self.retire(&mut runtime.state()));
    }
}

impl ActiveChannels for ChannelRuntime {
    fn active_channel(&self, name: &str) -> Option<ActiveChannel> {
        self.state().active.get(name).map(|active| ActiveChannel {
            config: active.channel.clone(),
            adapter: Arc::clone(&active.adapter),
        })
    }

    fn active_channels(&self) -> Vec<ActiveChannel> {
        self.state()
            .active
            .values()
            .map(|active| ActiveChannel {
                config: active.channel.clone(),
                adapter: Arc::clone(&active.adapter),
            })
            .collect()
    }
}

impl ChannelRuntime {
    pub fn new(
        pool: Arc<Pool>,
        factory: Arc<dyn AdapterFactory>,
        secrets: Arc<dyn SecretLookup>,
        policy: RetryPolicy,
        polling: Arc<PollingManager>,
    ) -> Self {
        Self::new_with_limiter(pool, factory, secrets, policy, polling, Arc::default())
    }

    /// Use the same channel limiter as the composed sender.
    pub fn new_with_limiter(
        pool: Arc<Pool>,
        factory: Arc<dyn AdapterFactory>,
        secrets: Arc<dyn SecretLookup>,
        policy: RetryPolicy,
        polling: Arc<PollingManager>,
        limiter: Arc<TokenBucketRateLimiter>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                pool,
                limiter,
                factory,
                secrets,
                policy,
                polling,
                transition: tokio::sync::Mutex::new(()),
                state: Mutex::new(State::default()),
                stops: watch::Sender::default(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn bind_rate_limit(&self, channel: &ChannelConfig, adapter: &Arc<dyn ChannelAdapter>) {
        let runtime = Arc::downgrade(&self.inner);
        let reporting_adapter = Arc::downgrade(adapter);
        let name = channel.name.clone();
        let channel_id = channel.id;
        adapter.bind_rate_limit(Arc::new(move |wait| {
            let (Some(runtime), Some(reporting_adapter)) =
                (runtime.upgrade(), reporting_adapter.upgrade())
            else {
                return;
            };
            let state = runtime.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.active.get(&name).is_some_and(|active| {
                active.channel.id == channel_id && Arc::ptr_eq(&active.adapter, &reporting_adapter)
            }) {
                runtime.limiter.set_backoff(channel_id, wait);
            }
        }));
    }

    fn generation(&self, channel_id: Uuid) -> u64 {
        self.state().generation(channel_id)
    }

    /// Mirrors committed configuration fields into the same live adapter selection.
    pub fn apply_active_config_patch(
        &self,
        selected: &ActiveChannel,
        values: &Map<String, Value>,
    ) -> bool {
        let mut state = self.state();
        let Some(active) = state.active.get_mut(&selected.config.name) else {
            return false;
        };
        if active.channel.id != selected.config.id
            || !Arc::ptr_eq(&active.adapter, &selected.adapter)
        {
            return false;
        }
        active.channel.config_json.extend(values.clone());
        true
    }

    /// Activate every enabled channel, scheduling a retry for each transient failure
    /// (Python's `start`). `gobby_chat` rows stay inert. Each lease starts the runtime again:
    /// what an earlier one left running ends first, and nothing connects once this one ended.
    pub async fn start(&self) -> Result<(), StoreError> {
        let lease = self.lease();
        self.clear(Some(&lease)).await;
        for channel in store::list_channels(&self.inner.pool, true).await? {
            if channel.channel_type != GOBBY_CHAT {
                self.activate_or_retry_while(&channel, &|| lease.is_current())
                    .await;
            }
        }
        Ok(())
    }

    /// The lease in force for the caller, for work that may outlive it.
    fn lease(&self) -> FenceCapture {
        let pool = &self.inner.pool;
        FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence())
    }

    /// The backoff of a failed activation, for its owner's own retries. None once stopped.
    pub fn retry_policy(&self) -> Option<RetryPolicy> {
        (!self.state().stopping).then_some(self.inner.policy)
    }

    /// Changes with every later stop, also when a start follows it at once.
    pub fn stops(&self) -> watch::Receiver<u64> {
        self.inner.stops.subscribe()
    }

    /// Connect the channel's adapter and publish it (Python's `activate_channel`). A failed
    /// connect disconnects the adapter; an activation that a deactivation or stop overtook
    /// disconnects it and answers [`ActivationError::Superseded`].
    pub async fn activate(&self, channel: &ChannelConfig) -> Result<(), ActivationError> {
        self.activate_at(channel, self.generation(channel.id), None, &|| true)
            .await
    }

    /// [`Self::activate`] bound to the channel's `generation` as its caller saw it and, for a
    /// retry, to that retry still owning the channel: both are checked, and `allowed` is asked,
    /// under the lock that publishes the adapter, so a deactivation or a no anywhere before that
    /// point supersedes it.
    /// A retry's `cancel`, notified only after a supersession, ends its published hook too.
    async fn activate_at(
        &self,
        channel: &ChannelConfig,
        generation: u64,
        retry: Option<(u64, &Notify)>,
        allowed: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), ActivationError> {
        let eligible = |state: &State| {
            !state.stopping
                && allowed()
                && state.generation(channel.id) == generation
                && retry.is_none_or(|(id, _)| {
                    state.retry_live(&channel.name, channel.id, generation, id)
                })
        };
        let attempt = {
            let _transition = self.inner.transition.lock().await;
            let mut state = self.state();
            if !eligible(&state)
                || state
                    .connecting
                    .get(&channel.name)
                    .is_some_and(|(id, _)| *id == channel.id)
            {
                return Err(ActivationError::Superseded);
            }
            if retry.is_none()
                && let Some(previous) = state.selected.insert(channel.name.clone(), channel.id)
                && previous != channel.id
            {
                // A retry may already hold a snapshot from before the replacement.
                // Invalidate that snapshot and wake the retry without losing its join handle.
                *state.generations.entry(previous).or_default() += 1;
                if let Some(stale) = state.retries.get(&channel.name)
                    && stale.channel_id == previous
                {
                    stale.cancel.notify_one();
                }
            }
            let key = (channel.id, state.next_connect_id);
            state.next_connect_id += 1;
            state.connecting.insert(channel.name.clone(), key);
            ConnectAttempt {
                runtime: self,
                name: &channel.name,
                key,
            }
        };
        let live = |state: &State| {
            eligible(state) && state.connecting.get(&channel.name) == Some(&attempt.key)
        };
        let adapter = self
            .inner
            .factory
            .adapter(&channel.channel_type)
            .ok_or_else(|| ActivationError::NoAdapter(channel.channel_type.clone()))?;
        self.bind_rate_limit(channel, &adapter);
        let webhook_base_url = self.inner.factory.webhook_base_url();
        let selected = crate::inbound_access::channel_for_adapter(
            channel,
            adapter.as_ref(),
            &webhook_base_url,
        );
        if let Err(error) = self
            .inner
            .factory
            .connect(adapter.as_ref(), &selected, self.inner.secrets.as_ref())
            .await
        {
            // Python suppresses the shutdown's own failure (`lifecycle.py:283-288`).
            drop(adapter.disconnect().await);
            return if live(&self.state()) {
                Err(error.into())
            } else {
                Err(ActivationError::Superseded)
            };
        }
        let handle = Handle::current();
        let gate = Gate::new();
        let mut connected = Connected {
            runtime: self,
            name: &channel.name,
            handle: handle.clone(),
            active: Some(Active {
                channel: selected.clone().into_owned(),
                adapter: Arc::clone(&adapter),
                job: None,
                gate: Arc::clone(&gate),
            }),
            runner: None,
        };
        // Armed before the hook, so an unwind from it still retires this generation (A18 H3).
        connected.runner = self.inner.factory.runner(&adapter, &selected, &gate);
        let transition = self.inner.transition.lock().await;
        // Polls start only under the transition lock, so none restarts before the removal.
        if live(&self.state()) {
            self.inner.polling.stop_polling(&channel.name).await;
        }
        let still_live = {
            let mut state = self.state();
            let still_live = live(&state);
            if still_live && let Some(active) = state.active.remove(&channel.name) {
                drop(retire(&mut state, &handle, &channel.name, active));
            }
            still_live
        };
        let should_poll = crate::inbound_access::should_poll(adapter.as_ref(), &webhook_base_url);
        let interval = channel
            .config_json
            .get("poll_interval")
            .and_then(Value::as_f64)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
        let published = still_live
            && self
                .insert_after_barriers(&channel.name, &live, &mut connected)
                .await?;
        drop(transition);
        if !published {
            if let Some(outcome) = connected.retire() {
                settled(outcome).await;
            }
            return Err(ActivationError::Superseded);
        }
        let mut guard = Published {
            runtime: self,
            name: &channel.name,
            handle,
            adapter: Some(Arc::clone(&adapter)),
        };
        let hook = self.inner.factory.published(&selected);
        match retry {
            Some((_, cancel)) => tokio::select! {
                () = hook => {}
                () = cancel.notified() => {}
            },
            None => hook.await,
        }
        let transition = self.inner.transition.lock().await;
        let retired = {
            let mut state = self.state();
            let still_live = live(&state);
            if still_live && should_poll {
                self.inner.polling.start_verified_polling(
                    &channel.name,
                    channel.id,
                    Arc::clone(&adapter),
                    interval,
                );
            }
            if still_live {
                guard.adapter = None;
                return Ok(());
            }
            guard.retire(&mut state)
        };
        drop(transition);
        if let Some(outcome) = retired {
            settled(outcome).await;
        }
        Err(ActivationError::Superseded)
    }

    /// Activate the channel, or record why it failed and, for a transient failure of an
    /// enabled channel, schedule its retry (Python's `_activate_or_retry`). True when the
    /// channel is active. Another channel's adapter or retry left under a reused name does
    /// not count as this channel's, and neither does its own superseded retry.
    pub async fn activate_or_retry(&self, channel: &ChannelConfig) -> bool {
        self.activate_or_retry_while(channel, &|| true).await
    }

    /// [`Self::activate_or_retry`] for a caller whose right to it can end: `allowed` is asked
    /// under the lock that each effect needs, and once it says no the activation is superseded.
    pub async fn activate_or_retry_while(
        &self,
        channel: &ChannelConfig,
        allowed: &(dyn Fn() -> bool + Sync),
    ) -> bool {
        {
            let state = self.state();
            let active = state.active.get(&channel.name);
            let active = active.is_some_and(|active| active.channel.id == channel.id);
            let current = (channel.id, state.generation(channel.id));
            let retry = state.retries.get(&channel.name);
            if active || retry.is_some_and(|retry| (retry.channel_id, retry.generation) == current)
            {
                return active;
            }
        }
        let lease = self.lease();
        let generation = self.generation(channel.id);
        let error = match self.activate_at(channel, generation, None, allowed).await {
            Ok(()) => return true,
            Err(ActivationError::Superseded) => return false,
            Err(error) => error,
        };
        let mut state = self.state();
        if state.stopping
            || !allowed()
            || state.generation(channel.id) != generation
            || state.selected.get(&channel.name) != Some(&channel.id)
        {
            return false;
        }
        let (detail, kind) = (activation_detail(&error), activation_kind(&error));
        let failure = InitFailure::new(channel.id, &detail, kind);
        state.record_init_failure(&channel.name, failure);
        if !(activation_transient(&error) && channel.enabled) {
            return false;
        }
        let id = state.next_retry_id;
        state.next_retry_id += 1;
        let cancel = Arc::new(Notify::new());
        // Spawned under the lock, so every pending retry holds its task for a drain.
        let task = tokio::spawn(self.clone().retry(
            channel.clone(),
            generation,
            id,
            Arc::clone(&cancel),
            lease,
        ));
        let replaced = state.retries.insert(
            channel.name.clone(),
            Retry {
                id,
                channel_id: channel.id,
                generation,
                attempts: 1,
                next_retry_at: after(self.inner.policy.base),
                cancel,
                task,
            },
        );
        if let Some(replaced) = replaced {
            state
                .replaced_retries
                .push((channel.name.clone(), replaced));
        }
        false
    }

    /// Retry a transiently failed activation with the policy's backoff until it succeeds,
    /// fails permanently, or the channel is deactivated, disabled, removed or replaced
    /// (Python's `_retry_activation`), or the lease that it was scheduled under ends.
    async fn retry(
        self,
        channel: ChannelConfig,
        generation: u64,
        id: u64,
        cancel: Arc<Notify>,
        lease: FenceCapture,
    ) {
        let name = channel.name.clone();
        let live = |state: &State| {
            lease.is_current() && state.retry_live(&name, channel.id, generation, id)
        };
        let mut delay = self.inner.policy.base;
        while !self.state().stopping {
            // A cancellation ends the sleep early; one that lands while the adapter connects
            // is seen by `activate`, which shuts the superseded adapter down.
            if tokio::time::timeout(delay, cancel.notified()).await.is_ok() {
                break;
            }
            if !live(&self.state()) {
                break;
            }
            let outcome = match store::channel_by_name(&self.inner.pool, &name).await {
                Ok(Some(current)) if current.id == channel.id && current.enabled => {
                    if !live(&self.state()) {
                        break;
                    }
                    // Asked again under the lock that each effect needs.
                    let allowed = || lease.is_current();
                    match self
                        .activate_at(&current, generation, Some((id, &cancel)), &allowed)
                        .await
                    {
                        Ok(()) | Err(ActivationError::Superseded) => break,
                        Err(error) => (
                            activation_detail(&error),
                            activation_kind(&error),
                            activation_transient(&error),
                        ),
                    }
                }
                Ok(_) => break,
                Err(error) => (
                    error.to_string(),
                    FailureKind::Unreachable,
                    store_outage(&error),
                ),
            };
            let (detail, kind, transient) = outcome;
            let mut state = self.state();
            // A deactivation or stop that cleared the state while this attempt ran wins.
            if !live(&state) {
                break;
            }
            state.record_init_failure(&name, InitFailure::new(channel.id, &detail, kind));
            if !transient {
                break;
            }
            delay = self.inner.policy.next_delay(delay);
            if let Some(retry) = state.retries.get_mut(&name) {
                retry.attempts += 1;
                retry.next_retry_at = after(delay);
            }
        }
        let mut state = self.state();
        if state.retries.get(&name).is_some_and(|retry| retry.id == id) {
            state.retries.remove(&name);
        }
        state.replaced_retries.retain(|(_, retry)| retry.id != id);
    }

    /// Disconnect the channel and clear its runtime state, cancelling and draining a pending
    /// retry and stopping its poll (Python's `deactivate_channel`). Passing the channel
    /// supersedes any activation still connecting it; a pending retry's activation is
    /// superseded either way.
    ///
    /// With the channel, everything that belongs to its ID ends, whatever name it runs under,
    /// and another channel that took over `name` keeps running. Without it, everything under
    /// `name` ends.
    pub async fn deactivate(&self, name: &str, channel: Option<&ChannelConfig>) {
        self.deactivate_while(name, channel, &|| true).await;
    }

    /// [`Self::deactivate`] for a caller whose right to it can end: `allowed` is asked once the
    /// transition lock is held. False when it said no and nothing was touched; a teardown that
    /// has begun runs to its end.
    pub async fn deactivate_while(
        &self,
        name: &str,
        channel: Option<&ChannelConfig>,
        allowed: &(dyn Fn() -> bool + Sync),
    ) -> bool {
        let owned = |entry: &str, id: Uuid| {
            channel.map_or_else(|| entry == name, |channel| channel.id == id)
        };
        let transition = self.inner.transition.lock().await;
        if !allowed() {
            return false;
        }
        // Publication needs the transition lock, so no poll starts for the channel after this.
        let polled: Vec<String> = if channel.is_some() {
            let state = self.state();
            let active = state.active.iter();
            active
                .filter(|(entry, active)| owned(entry, active.channel.id))
                .map(|(entry, _)| entry.clone())
                .collect()
        } else {
            vec![name.to_owned()]
        };
        for entry in &polled {
            self.inner.polling.stop_polling(entry).await;
        }
        let handle = Handle::current();
        let (retries, outcomes) = {
            let mut guard = self.state();
            let state = &mut *guard;
            let pending = state
                .retries
                .extract_if(|entry, retry| owned(entry, retry.channel_id));
            let mut retries: Vec<Retry> = pending.map(|(_, retry)| retry).collect();
            // A replaced retry was superseded when its successor took the name.
            let superseded = channel
                .map(|channel| channel.id)
                .into_iter()
                .chain(retries.iter().map(|retry| retry.channel_id))
                .collect::<std::collections::HashSet<_>>();
            for channel_id in superseded {
                *state.generations.entry(channel_id).or_default() += 1;
            }
            let replaced = state
                .replaced_retries
                .extract_if(.., |(entry, retry)| owned(entry, retry.channel_id));
            retries.extend(replaced.map(|(_, retry)| retry));
            state.selected.retain(|entry, id| !owned(entry, *id));
            state.connecting.retain(|entry, (id, _)| !owned(entry, *id));
            state
                .init_errors
                .retain(|entry, failure| !owned(entry, failure.channel_id));
            let active: Vec<(String, Active)> = state
                .active
                .extract_if(|entry, active| owned(entry, active.channel.id))
                .collect();
            if let Some(channel) = channel.or(active.first().map(|(_, active)| &active.channel)) {
                self.inner.limiter.remove_channel(channel.id);
            }
            let outcomes: Vec<_> = active
                .into_iter()
                .map(|(entry, active)| retire(state, &handle, &entry, active))
                .collect();
            (retries, outcomes)
        };
        for outcome in outcomes {
            settled(outcome).await;
        }
        drop(transition);
        for retry in retries {
            retry.drain().await;
        }
        true
    }

    /// Cancel every retry, stop every poll, disconnect every adapter and clear the runtime
    /// state (Python's `stop`).
    pub async fn stop(&self) {
        self.clear(None).await;
    }

    /// [`Self::stop`], or the same for a start under `starting`: the runtime can connect
    /// again afterwards. A start whose lease ended while it waited leaves its successor alone.
    async fn clear(&self, starting: Option<&FenceCapture>) {
        let transition = self.inner.transition.lock().await;
        if starting.is_some_and(|lease| !lease.is_current()) {
            return;
        }
        self.inner.polling.stop_all().await;
        let handle = Handle::current();
        let (retries, outcomes) = {
            let mut state = self.state();
            state.stopping = starting.is_none();
            self.inner.stops.send_modify(|stops| *stops += 1);
            state.selected.clear();
            state.connecting.clear();
            state.init_errors.clear();
            let mut retries: Vec<Retry> = state.retries.drain().map(|(_, retry)| retry).collect();
            retries.extend(state.replaced_retries.drain(..).map(|(_, retry)| retry));
            (retries, retire_all(&mut state, &handle))
        };
        for outcome in outcomes {
            settled(outcome).await;
        }
        drop(transition);
        for retry in retries {
            retry.drain().await;
        }
    }

    /// Whether the channel's adapter is connected.
    pub fn is_active(&self, name: &str) -> bool {
        self.state().active.contains_key(name)
    }

    /// The channel's pending retry (Python's `retry_status`).
    pub fn retry_status(&self, name: &str) -> Map<String, Value> {
        retry_fields(&self.state(), name)
    }

    /// The runtime fields Python's `channel_to_dict` adds to a channel row: `active`,
    /// `init_error` and the retry status.
    pub fn runtime_fields(&self, name: &str) -> Map<String, Value> {
        let state = self.state();
        let mut fields = Map::new();
        fields.insert("active".into(), state.active.contains_key(name).into());
        fields.insert("init_error".into(), init_error(&state, name));
        fields.extend(retry_fields(&state, name));
        fields
    }

    /// The channel's health (Python's `get_channel_status`): its connected adapter's
    /// capabilities when active, its stored row and last failure when not, and `not_found`
    /// when no channel has the name.
    pub async fn channel_status(&self, name: &str) -> Result<Map<String, Value>, StoreError> {
        {
            let state = self.state();
            if let Some(active) = state.active.get(name) {
                let mut status = object(json!({
                    "name": name,
                    "channel_type": active.channel.channel_type,
                    "status": "active",
                    "active": true,
                    "enabled": active.channel.enabled,
                    "supports_webhooks": active.adapter.supports_webhooks(),
                    "supports_polling": active.adapter.supports_polling(),
                    "is_polling": self.inner.polling.is_polling(name),
                    "init_error": null,
                }));
                status.extend(retry_fields(&state, name));
                return Ok(status);
            }
        }
        let Some(channel) = store::channel_by_name(&self.inner.pool, name).await? else {
            return Ok(object(
                json!({"name": name, "status": "not_found", "active": false}),
            ));
        };
        let state = self.state();
        let mut status = object(json!({
            "name": name,
            "channel_type": channel.channel_type,
            "status": "inactive",
            "active": false,
            "enabled": channel.enabled,
            "init_error": init_error(&state, name),
        }));
        status.extend(retry_fields(&state, name));
        Ok(status)
    }
}

fn retry_fields(state: &State, name: &str) -> Map<String, Value> {
    let retry = state.retries.get(name);
    object(json!({
        "retry_pending": retry.is_some(),
        "retry_attempts": retry.map_or(0, |retry| retry.attempts),
        "next_retry_at": retry.map(|retry| python_isoformat(&retry.next_retry_at)),
    }))
}

fn init_error(state: &State, name: &str) -> Value {
    let failure = state.init_errors.get(name);
    failure.map_or(Value::Null, |failure| failure.detail.clone().into())
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn after(delay: Duration) -> DateTime<Utc> {
    Utc::now() + chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::MAX)
}

#[cfg(test)]
mod tests;
