//! The native polling manager: one background poll loop for each channel whose platform the
//! daemon pulls from. It ports Python's `PollingManager`
//! (`src/gobby/communications/polling.py:23-152`).
//!
//! Python's manager polls every channel until COMMS-2 activates, so nothing starts a loop
//! here yet. Storage, routing and the operator drain stay behind [`InboundSink`] until their
//! pair lands.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_core::redaction::redact_and_bound;
use gobby_core::route_family::BoxFut;
use tokio::task::JoinHandle;

use crate::adapter::{AdapterError, ChannelAdapter, InboundDelivery, InboundMessage};
use crate::runtime::RetryPolicy;

/// The poll interval of a channel that sets none (`polling.py:26`).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// The shortest poll interval. Python takes a channel's `poll_interval` as given, so zero
/// polls without pause; a shorter interval is raised to this one.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The longest logged failure text, in characters.
const LOGGED_ERROR_MAX_CHARS: usize = 512;

/// Why the sink could not take a poll's messages. The poll loop logs its text, so the text
/// never carries message content or a credential.
pub type SinkError = Box<dyn Error + Send + Sync>;

/// Where polled messages go (Python's `handle_inbound_messages` and
/// `drain_operator_messages`).
pub trait InboundSink: Send + Sync {
    /// Return the handled deliveries, including definitive refusals and durable duplicates.
    /// A retryable failure returns an error, even if other messages in the batch were stored.
    /// Callers must withhold acknowledgment or cursor advance on that error.
    fn handle_inbound<'a>(
        &'a self,
        channel_name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>>;

    /// Admit a webhook against the same channel identity used for verification.
    fn handle_verified_inbound<'a>(
        &'a self,
        _channel_name: &'a str,
        _channel_id: uuid::Uuid,
        _messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async { Err("verified inbound storage unavailable".into()) })
    }

    /// A poll found nothing new: deliver what waits for the channel's operator.
    fn idle<'a>(&'a self, channel_name: &'a str) -> BoxFut<'a, Result<(), SinkError>>;

    /// Drain only for the channel identity selected by the poll owner.
    fn idle_verified<'a>(
        &'a self,
        _channel_name: &'a str,
        _channel_id: uuid::Uuid,
    ) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async { Err("verified idle storage unavailable".into()) })
    }
}

/// The channels' poll loops. A failed poll backs off from `backoff.base`, doubling up to
/// `backoff.max`; a poll that succeeds resets the backoff and waits the channel's interval.
pub struct PollingManager {
    sink: Arc<dyn InboundSink>,
    default_interval: Duration,
    backoff: RetryPolicy,
    loops: Mutex<HashMap<String, JoinHandle<()>>>,
}

impl PollingManager {
    pub fn new(
        sink: Arc<dyn InboundSink>,
        default_interval: Duration,
        backoff: RetryPolicy,
    ) -> Self {
        Self {
            sink,
            default_interval,
            backoff,
            loops: Mutex::default(),
        }
    }

    /// Start polls for the selected channel and its connected adapter.
    pub fn start_verified_polling(
        &self,
        channel_name: &str,
        channel_id: uuid::Uuid,
        adapter: Arc<dyn ChannelAdapter>,
        interval: Option<Duration>,
    ) -> bool {
        self.start(channel_name, Some(channel_id), adapter, interval)
    }

    fn loops(&self) -> MutexGuard<'_, HashMap<String, JoinHandle<()>>> {
        self.loops.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Start the channel's poll loop, every `interval` or the default, and never more often
    /// than [`MIN_POLL_INTERVAL`]. A channel already polling keeps its loop and the call
    /// answers `false`.
    pub fn start_polling(
        &self,
        channel_name: &str,
        adapter: Arc<dyn ChannelAdapter>,
        interval: Option<Duration>,
    ) -> bool {
        self.start(channel_name, None, adapter, interval)
    }

    fn start(
        &self,
        channel_name: &str,
        channel_id: Option<uuid::Uuid>,
        adapter: Arc<dyn ChannelAdapter>,
        interval: Option<Duration>,
    ) -> bool {
        let mut loops = self.loops();
        if loops
            .get(channel_name)
            .is_some_and(|running| !running.is_finished())
        {
            tracing::warn!(channel = channel_name, "already polling the channel");
            return false;
        }
        let poll = Poll {
            channel_name: channel_name.to_owned(),
            channel_id,
            adapter,
            sink: Arc::clone(&self.sink),
            interval: interval
                .unwrap_or(self.default_interval)
                .max(MIN_POLL_INTERVAL),
            backoff: self.backoff,
        };
        loops.insert(channel_name.to_owned(), tokio::spawn(poll.run()));
        true
    }

    /// Stop the channel's poll loop and wait until it has stopped. A poll in flight is
    /// cancelled at its next await, as Python's task cancellation does.
    pub async fn stop_polling(&self, channel_name: &str) {
        let running = self.loops().remove(channel_name);
        if let Some(running) = running {
            running.abort();
            drop(running.await);
        }
    }

    /// Stop every poll loop and wait until each has stopped.
    pub async fn stop_all(&self) {
        let running: Vec<JoinHandle<()>> = self.loops().drain().map(|(_, loop_)| loop_).collect();
        // Abort every loop before the first await: a stop cancelled at that await must leave
        // no untracked loop running.
        for running in &running {
            running.abort();
        }
        for running in running {
            drop(running.await);
        }
    }

    /// Whether the channel's poll loop is running.
    pub fn is_polling(&self, channel_name: &str) -> bool {
        self.loops()
            .get(channel_name)
            .is_some_and(|running| !running.is_finished())
    }
}

impl Drop for PollingManager {
    fn drop(&mut self) {
        for (_, running) in self.loops().drain() {
            running.abort();
        }
    }
}

/// Why one poll failed.
#[derive(Debug)]
enum PollError {
    Adapter(AdapterError),
    Sink(SinkError),
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Adapter(error) => write!(f, "{error}"),
            Self::Sink(_) => f.write_str("communications inbound storage unavailable"),
        }
    }
}

impl Error for PollError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Adapter(error) => Some(error),
            Self::Sink(error) => Some(error.as_ref()),
        }
    }
}

/// One channel's poll loop (Python's `_poll_loop`).
struct Poll {
    channel_name: String,
    channel_id: Option<uuid::Uuid>,
    adapter: Arc<dyn ChannelAdapter>,
    sink: Arc<dyn InboundSink>,
    interval: Duration,
    backoff: RetryPolicy,
}

impl Poll {
    async fn run(self) {
        let mut delay = self.backoff.base.min(self.backoff.max);
        let mut failures: u32 = 0;
        let mut detail_logged = false;
        loop {
            match self.once().await {
                Ok(()) => {
                    delay = self.backoff.base.min(self.backoff.max);
                    failures = 0;
                    detail_logged = false;
                    tokio::time::sleep(self.interval).await;
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    let wait = delay;
                    delay = self.backoff.next_delay(delay);
                    self.log_failure(&error, failures, wait, &mut detail_logged);
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    /// Poll once: store what arrived and acknowledge what was stored, or let the sink
    /// deliver the operator's waiting messages when nothing arrived.
    async fn once(&self) -> Result<(), PollError> {
        let messages = self
            .adapter
            .inbound(InboundDelivery::Poll)
            .await
            .map_err(PollError::Adapter)?;
        if messages.is_empty() {
            return match self.channel_id {
                Some(id) => self.sink.idle_verified(&self.channel_name, id),
                None => self.sink.idle(&self.channel_name),
            }
            .await
            .map_err(PollError::Sink);
        }
        let stored = match self.channel_id {
            Some(id) => self
                .sink
                .handle_verified_inbound(&self.channel_name, id, messages),
            None => self.sink.handle_inbound(&self.channel_name, messages),
        }
        .await
        .map_err(PollError::Sink)?;
        if !stored.is_empty() {
            self.adapter
                .acknowledge(&stored)
                .await
                .map_err(PollError::Adapter)?;
        }
        Ok(())
    }

    /// The backoff absorbs an unreachable platform, which logs nothing. Any other failure
    /// logs at error once per streak of failures and one warning line after that, so an
    /// outage cannot flood the log (`polling.py:126-150`). The text passes the redaction
    /// boundary first and is bounded. Adapter errors carry safe diagnostic text. Sink
    /// errors can carry storage or interaction details, so only their fixed message is logged.
    fn log_failure(
        &self,
        error: &PollError,
        failures: u32,
        wait: Duration,
        detail_logged: &mut bool,
    ) {
        if matches!(error, PollError::Adapter(AdapterError::Transient(_))) {
            return;
        }
        let error = redact_and_bound(&error.to_string(), LOGGED_ERROR_MAX_CHARS)
            .unwrap_or_else(|_| "error text withheld".to_owned());
        let backoff_seconds = wait.as_secs_f64();
        if *detail_logged {
            tracing::warn!(
                channel = %self.channel_name,
                failures,
                backoff_seconds,
                "error polling the channel: {error}"
            );
        } else {
            tracing::error!(
                channel = %self.channel_name,
                backoff_seconds,
                "error polling the channel: {error}"
            );
            *detail_logged = true;
        }
    }
}
