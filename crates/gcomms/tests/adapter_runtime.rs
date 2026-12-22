//! The native channel runtime keeps Python's adapter runtime state
//! (`src/gobby/communications/lifecycle.py`): which channel is active, why one failed to
//! connect, the activation retry and its backoff, and the channel status. The adapters are
//! fakes with scripted connect results; the channel rows live in an isolated run database.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::{DEFAULT_POLL_INTERVAL, InboundSink, PollingManager, SinkError};
use gobby_comms::runtime::{
    ActivationError, ActiveChannels, AdapterFactory, ChannelRuntime, INIT_ERROR_MAX_CHARS,
    RetryPolicy,
};
use gobby_comms::store;
use gobby_core::redaction::TRUNCATION_MARKER;
use gobby_core::route_family::BoxFut;
use hub::Fixture;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

const FAKE: &str = "fake";

/// One scripted connect: an optional gate the connect waits on, then its result.
type Step = (Option<Arc<Notify>>, Result<(), AdapterError>);

/// What every adapter one factory built has done, and the connect results still to give.
#[derive(Default)]
struct Ledger {
    script: Mutex<VecDeque<Step>>,
    connects: AtomicUsize,
    disconnects: AtomicUsize,
}

impl Ledger {
    fn connects(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }

    fn disconnects(&self) -> usize {
        self.disconnects.load(Ordering::SeqCst)
    }
}

struct FakeAdapter {
    ledger: Arc<Ledger>,
}

impl ChannelAdapter for FakeAdapter {
    fn supports_webhooks(&self) -> bool {
        true
    }

    fn supports_polling(&self) -> bool {
        false
    }

    fn connect<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            self.ledger.connects.fetch_add(1, Ordering::SeqCst);
            let step = self
                .ledger
                .script
                .lock()
                .map(|mut script| script.pop_front())
                .unwrap_or_default();
            let (gate, result) = step.unwrap_or((None, Ok(())));
            if let Some(gate) = gate {
                gate.notified().await;
            }
            result
        })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async move {
            self.ledger.disconnects.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn inbound<'a>(
        &'a self,
        _delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn acknowledge<'a>(&'a self, _stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn outbound<'a>(&'a self, _message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn send_attachment<'a>(
        &'a self,
        _message: &'a OutboundMessage,
        _attachment: &'a OutboundAttachment,
        _bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }

    fn fetch_attachment<'a>(
        &'a self,
        _attachment: &'a InboundAttachment,
        _into: &'a Path,
        _max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async { Err(AdapterError::Unsupported) })
    }
}

/// Serves the `fake` type and, to show the runtime never asks for it, `gobby_chat`.
struct FakeFactory {
    ledger: Arc<Ledger>,
    asked: Mutex<Vec<String>>,
}

impl AdapterFactory for FakeFactory {
    fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>> {
        if let Ok(mut asked) = self.asked.lock() {
            asked.push(channel_type.to_owned());
        }
        [FAKE, "gobby_chat"].contains(&channel_type).then(|| {
            Arc::new(FakeAdapter {
                ledger: Arc::clone(&self.ledger),
            }) as Arc<dyn ChannelAdapter>
        })
    }
}

struct NoSecrets;

impl SecretLookup for NoSecrets {
    fn resolve(&self, _name: &str) -> Option<String> {
        None
    }
}

/// Takes every poll and stores nothing.
struct NoInbound;

impl InboundSink for NoInbound {
    fn handle_inbound<'a>(
        &'a self,
        _channel_name: &'a str,
        _messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn idle<'a>(&'a self, _channel_name: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async { Ok(()) })
    }
}

struct Harness {
    db: Fixture,
    ledger: Arc<Ledger>,
    factory: Arc<FakeFactory>,
    polling: Arc<PollingManager>,
    runtime: ChannelRuntime,
}

impl Harness {
    /// `None` when no test hub is configured.
    async fn open(policy: RetryPolicy, script: Vec<Step>) -> Result<Option<Self>> {
        let Some(db) = Fixture::open().await? else {
            return Ok(None);
        };
        let ledger = Arc::new(Ledger {
            script: Mutex::new(script.into()),
            ..Ledger::default()
        });
        let factory = Arc::new(FakeFactory {
            ledger: Arc::clone(&ledger),
            asked: Mutex::default(),
        });
        let polling = Arc::new(PollingManager::new(
            Arc::new(NoInbound),
            DEFAULT_POLL_INTERVAL,
            RetryPolicy::default(),
        ));
        let runtime = ChannelRuntime::new(
            Arc::clone(&db.pool),
            Arc::clone(&factory) as Arc<dyn AdapterFactory>,
            Arc::new(NoSecrets),
            policy,
            Arc::clone(&polling),
        );
        Ok(Some(Self {
            db,
            ledger,
            factory,
            polling,
            runtime,
        }))
    }

    /// Insert a channel row as Python's store writes it and read it back through the store.
    async fn channel(
        &self,
        name: &str,
        channel_type: &str,
        enabled: Option<bool>,
    ) -> Result<ChannelConfig> {
        self.db
            .client
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
                 VALUES (gen_random_uuid(), $1, $2, $3, '{\"token\": \"$secret:bot\"}'::jsonb)",
                &[&channel_type, &name, &enabled],
            )
            .await
            .context("insert a channel")?;
        store::channel_by_name(&self.db.pool, name)
            .await?
            .context("the inserted channel reads back")
    }

    fn asked(&self) -> Vec<String> {
        self.factory
            .asked
            .lock()
            .map(|asked| asked.clone())
            .unwrap_or_default()
    }
}

fn policy(base_ms: u64, max_ms: u64) -> RetryPolicy {
    RetryPolicy {
        base: Duration::from_millis(base_ms),
        max: Duration::from_millis(max_ms),
    }
}

/// A policy whose retry never fires within a test.
fn slow() -> RetryPolicy {
    policy(60_000, 60_000)
}

fn fail(error: AdapterError) -> Step {
    (None, Err(error))
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Wait up to ten seconds for `condition`.
async fn eventually(what: &str, condition: impl Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        if Instant::now() > deadline {
            bail!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

/// An active channel carries every runtime key `channel_to_dict` adds, and its status names
/// the adapter's capabilities, with no native poll running yet.
#[tokio::test]
async fn an_active_channel_reports_every_runtime_key() -> Result<()> {
    let Some(h) = Harness::open(slow(), vec![]).await? else {
        return Ok(());
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;

    let activated = h.runtime.activate(&channel).await;
    assert_eq!(activated, Ok(()));
    assert!(h.runtime.is_active("alerts"));
    assert_eq!(
        h.runtime.runtime_fields("alerts"),
        object(json!({
            "active": true,
            "init_error": null,
            "retry_pending": false,
            "retry_attempts": 0,
            "next_retry_at": null,
        }))
    );
    assert_eq!(
        h.runtime.channel_status("alerts").await?,
        object(json!({
            "name": "alerts",
            "channel_type": FAKE,
            "status": "active",
            "active": true,
            "enabled": true,
            "supports_webhooks": true,
            "supports_polling": false,
            "is_polling": false,
            "init_error": null,
            "retry_pending": false,
            "retry_attempts": 0,
            "next_retry_at": null,
        }))
    );
    Ok(())
}

/// The webhook ingress finds a channel only while its adapter is connected. Without a test hub
/// this fails instead of passing untested.
#[tokio::test]
async fn only_a_connected_channel_is_found_with_its_adapter() -> Result<()> {
    let h = Harness::open(slow(), vec![])
        .await?
        .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let channel = h.channel("alerts", FAKE, Some(true)).await?;
    assert!(h.runtime.active_channel("alerts").is_none());

    assert_eq!(h.runtime.activate(&channel).await, Ok(()));
    let found = h.runtime.active_channel("alerts");
    assert!(found.is_some(), "the connected channel is found");
    let found = found.context("the connected channel")?;
    assert_eq!(found.config, channel);
    assert!(found.adapter.supports_webhooks());
    assert!(h.runtime.active_channel("other").is_none());

    h.runtime.deactivate("alerts", Some(&channel)).await;
    assert!(h.runtime.active_channel("alerts").is_none());
    Ok(())
}

/// An active channel's status reads the polling manager, and deactivating the channel stops
/// its poll (`lifecycle.py:404, 585`).
#[tokio::test]
async fn the_status_reports_the_poll_and_deactivate_stops_it() -> Result<()> {
    let Some(h) = Harness::open(slow(), vec![]).await? else {
        return Ok(());
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;
    assert_eq!(h.runtime.activate(&channel).await, Ok(()));
    let poller = Arc::new(FakeAdapter {
        ledger: Arc::clone(&h.ledger),
    });
    assert!(h.polling.start_polling("alerts", poller, None));
    assert_eq!(
        h.runtime.channel_status("alerts").await?["is_polling"],
        json!(true)
    );

    h.runtime.deactivate("alerts", Some(&channel)).await;
    assert!(!h.polling.is_polling("alerts"));
    assert_eq!(
        h.runtime.channel_status("alerts").await?["status"],
        json!("inactive")
    );
    Ok(())
}

/// A permanent failure records a redacted init error bounded to 512 characters, shuts the
/// adapter down, and schedules no retry.
#[tokio::test]
async fn a_permanent_failure_records_a_bounded_redacted_error_and_no_retry() -> Result<()> {
    let detail = format!(
        "401 from https://api.telegram.org/bot123456:SECRET-token/getMe {}",
        "z".repeat(600)
    );
    let Some(h) = Harness::open(slow(), vec![fail(AdapterError::Config(detail))]).await? else {
        return Ok(());
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;

    // The retry is scheduled, or not, before `activate_or_retry` returns.
    assert!(!h.runtime.activate_or_retry(&channel).await);

    let fields = h.runtime.runtime_fields("alerts");
    let error = fields["init_error"].as_str().unwrap_or_default();
    assert!(
        error.starts_with("401 from https://api.telegram.org/bot<redacted>/getMe zzz"),
        "{error:?}"
    );
    assert!(!error.contains("SECRET-token"));
    assert_eq!(error.chars().count(), INIT_ERROR_MAX_CHARS);
    assert!(error.ends_with(TRUNCATION_MARKER));
    assert_eq!(fields["active"], json!(false));
    assert_eq!(fields["retry_pending"], json!(false));
    assert_eq!(fields["retry_attempts"], json!(0));
    assert_eq!(h.ledger.connects(), 1);
    assert_eq!(h.ledger.disconnects(), 1, "the failed adapter shut down");
    Ok(())
}

/// A channel type no adapter serves records Python's error text, with its `repr` quoting,
/// and the stored row's inactive status carries it.
#[tokio::test]
async fn an_unknown_type_records_the_missing_adapter() -> Result<()> {
    let Some(h) = Harness::open(slow(), vec![]).await? else {
        return Ok(());
    };
    let channel = h.channel("pager", "x", Some(true)).await?;

    assert_eq!(
        h.runtime.activate(&channel).await,
        Err(ActivationError::NoAdapter("x".into()))
    );
    assert!(!h.runtime.activate_or_retry(&channel).await);

    assert_eq!(
        h.runtime.channel_status("pager").await?,
        object(json!({
            "name": "pager",
            "channel_type": "x",
            "status": "inactive",
            "active": false,
            "enabled": true,
            "init_error": "No adapter registered for channel type 'x'",
            "retry_pending": false,
            "retry_attempts": 0,
            "next_retry_at": null,
        }))
    );
    assert_eq!(
        ActivationError::NoAdapter("it's".into()).to_string(),
        "No adapter registered for channel type \"it's\""
    );
    Ok(())
}

/// A transient failure schedules a retry; each failed attempt counts, and the success that
/// ends it clears the error and the retry.
#[tokio::test]
async fn a_transient_failure_retries_until_it_connects() -> Result<()> {
    let gate = Arc::new(Notify::new());
    let Some(h) = Harness::open(
        policy(20, 40),
        vec![
            fail(AdapterError::Transient("connect timed out".into())),
            fail(AdapterError::Transient("HTTP 503".into())),
            (Some(Arc::clone(&gate)), Ok(())),
        ],
    )
    .await?
    else {
        return Ok(());
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;

    assert!(!h.runtime.activate_or_retry(&channel).await);
    let first = h.runtime.runtime_fields("alerts");
    assert_eq!(first["init_error"], json!("connect timed out"));
    assert_eq!(first["retry_pending"], json!(true));
    assert_eq!(first["retry_attempts"], json!(1));

    eventually("the third connect", || h.ledger.connects() == 3).await?;
    let second = h.runtime.runtime_fields("alerts");
    assert_eq!(second["init_error"], json!("HTTP 503"));
    assert_eq!(second["retry_pending"], json!(true));
    assert_eq!(second["retry_attempts"], json!(2));
    assert_eq!(second["active"], json!(false));

    gate.notify_one();
    eventually("the retry to connect", || h.runtime.is_active("alerts")).await?;
    eventually("the retry to finish", || {
        h.runtime.retry_status("alerts")["retry_pending"] == json!(false)
    })
    .await?;
    assert_eq!(
        h.runtime.runtime_fields("alerts"),
        object(json!({
            "active": true,
            "init_error": null,
            "retry_pending": false,
            "retry_attempts": 0,
            "next_retry_at": null,
        }))
    );
    assert_eq!(h.ledger.disconnects(), 2, "each failed adapter shut down");
    Ok(())
}

/// The pending retry's time is the base delay from now, written as Python's `isoformat`.
#[tokio::test]
async fn next_retry_at_is_the_base_delay_from_now() -> Result<()> {
    let Some(h) = Harness::open(
        slow(),
        vec![fail(AdapterError::Transient("HTTP 429".into()))],
    )
    .await?
    else {
        return Ok(());
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;

    let before = Utc::now();
    assert!(!h.runtime.activate_or_retry(&channel).await);
    let after = Utc::now();

    let status = h.runtime.retry_status("alerts");
    let text = status["next_retry_at"].as_str().unwrap_or_default();
    assert!(text.ends_with("+00:00"), "{text:?}");
    let at = DateTime::parse_from_rfc3339(text)?.with_timezone(&Utc);
    let base = chrono::Duration::seconds(60);
    assert!(
        at >= before + base - chrono::Duration::milliseconds(1) && at <= after + base,
        "{at} is not 60s after the failure"
    );
    assert_eq!(status["retry_pending"], json!(true));
    assert_eq!(status["retry_attempts"], json!(1));
    h.runtime.stop().await;
    Ok(())
}

/// The backoff doubles from five seconds and holds at the 300-second cap.
#[test]
fn the_backoff_doubles_to_its_cap() {
    let policy = RetryPolicy::default();
    assert_eq!(policy.base, Duration::from_secs(5));
    assert_eq!(policy.max, Duration::from_secs(300));
    let mut delay = policy.base;
    let mut delays = Vec::new();
    for _ in 0..8 {
        delay = policy.next_delay(delay);
        delays.push(delay.as_secs());
    }
    assert_eq!(delays, [10, 20, 40, 80, 160, 300, 300, 300]);
}

/// Deactivating a channel cancels its pending retry and clears its error. A second channel's
/// retry, scheduled later with the same delay, is the clock: once it has connected, the
/// cancelled retry's time has passed too.
#[tokio::test]
async fn deactivate_cancels_the_retry() -> Result<()> {
    let Some(h) = Harness::open(
        policy(20, 40),
        vec![
            fail(AdapterError::Transient("HTTP 502".into())),
            fail(AdapterError::Transient("HTTP 502".into())),
        ],
    )
    .await?
    else {
        return Ok(());
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;
    let clock = h.channel("clock", FAKE, Some(true)).await?;

    assert!(!h.runtime.activate_or_retry(&channel).await);
    h.runtime.deactivate("alerts", Some(&channel)).await;
    assert!(!h.runtime.activate_or_retry(&clock).await);
    eventually("the later retry to connect", || {
        h.runtime.is_active("clock")
    })
    .await?;

    assert_eq!(
        h.runtime.runtime_fields("alerts"),
        object(json!({
            "active": false,
            "init_error": null,
            "retry_pending": false,
            "retry_attempts": 0,
            "next_retry_at": null,
        }))
    );
    assert_eq!(
        h.ledger.connects(),
        3,
        "one connect each, plus the later retry: the cancelled retry never connected"
    );
    Ok(())
}

/// A deactivation that overtakes a connect in flight supersedes it: the adapter that
/// finishes connecting is shut down and never published.
#[tokio::test]
async fn a_deactivation_supersedes_a_connect_in_flight() -> Result<()> {
    let gate = Arc::new(Notify::new());
    let Some(h) = Harness::open(slow(), vec![(Some(Arc::clone(&gate)), Ok(()))]).await? else {
        return Ok(());
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;

    let connecting = {
        let runtime = h.runtime.clone();
        let channel = channel.clone();
        tokio::spawn(async move { runtime.activate(&channel).await })
    };
    eventually("the connect to start", || h.ledger.connects() == 1).await?;
    h.runtime.deactivate("alerts", Some(&channel)).await;
    gate.notify_one();

    assert_eq!(connecting.await?, Err(ActivationError::Superseded));
    assert!(!h.runtime.is_active("alerts"));
    assert_eq!(
        h.ledger.disconnects(),
        1,
        "the superseded adapter shut down"
    );
    Ok(())
}

/// What a teardown during a retry's connect left behind.
struct Drained {
    /// The teardown was still running when the connect was released.
    waited: bool,
    disconnects: usize,
    fields: Map<String, Value>,
}

/// The state a drained teardown leaves: two shut-down adapters (the failed one and the
/// retry's) and a channel with no runtime state.
fn assert_drained(drained: &Drained) {
    assert!(drained.waited, "the teardown waits for the retry");
    assert_eq!(
        drained.disconnects, 2,
        "the failed adapter and the retry's adapter both shut down"
    );
    assert_eq!(
        drained.fields,
        object(json!({
            "active": false,
            "init_error": null,
            "retry_pending": false,
            "retry_attempts": 0,
            "next_retry_at": null,
        }))
    );
}

/// Tear the runtime down while a retry's connect is in flight, then let the connect finish.
/// `None` when no test hub is configured.
async fn teardown_during_a_retry_connect(stop: bool) -> Result<Option<Drained>> {
    let gate = Arc::new(Notify::new());
    let Some(h) = Harness::open(
        policy(20, 40),
        vec![
            fail(AdapterError::Transient("HTTP 503".into())),
            (Some(Arc::clone(&gate)), Ok(())),
        ],
    )
    .await?
    else {
        return Ok(None);
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;

    assert!(!h.runtime.activate_or_retry(&channel).await);
    eventually("the retry's connect", || h.ledger.connects() == 2).await?;
    let teardown = {
        let runtime = h.runtime.clone();
        tokio::spawn(async move {
            if stop {
                runtime.stop().await;
            } else {
                runtime.deactivate("alerts", None).await;
            }
        })
    };
    eventually("the teardown to take the retry", || {
        h.runtime.retry_status("alerts")["retry_pending"] == json!(false)
    })
    .await?;
    let waited = !teardown.is_finished();
    gate.notify_one();
    teardown.await?;

    Ok(Some(Drained {
        waited,
        disconnects: h.ledger.disconnects(),
        fields: h.runtime.runtime_fields("alerts"),
    }))
}

/// A deactivation during a retry's connect waits for it and shuts its adapter down.
#[tokio::test]
async fn deactivate_drains_a_retry_connect_in_flight() -> Result<()> {
    if let Some(drained) = teardown_during_a_retry_connect(false).await? {
        assert_drained(&drained);
    }
    Ok(())
}

/// A stop during a retry's connect waits for it and shuts its adapter down.
#[tokio::test]
async fn stop_drains_a_retry_connect_in_flight() -> Result<()> {
    if let Some(drained) = teardown_during_a_retry_connect(true).await? {
        assert_drained(&drained);
    }
    Ok(())
}

/// A retry stops without connecting once the channel's row is disabled, keeping the last
/// error.
#[tokio::test]
async fn a_retry_stops_when_the_channel_is_disabled() -> Result<()> {
    let Some(h) = Harness::open(
        policy(20, 40),
        vec![fail(AdapterError::Transient("HTTP 500".into()))],
    )
    .await?
    else {
        return Ok(());
    };
    let channel = h.channel("alerts", FAKE, Some(true)).await?;
    // The row is disabled before the first attempt; the copy in hand still says enabled, so
    // the attempt schedules a retry, and the retry finds the stored row disabled.
    h.db.client
        .execute(
            "UPDATE comms_channels SET enabled = false WHERE name = 'alerts'",
            &[],
        )
        .await?;

    assert!(!h.runtime.activate_or_retry(&channel).await);
    assert_eq!(
        h.runtime.retry_status("alerts")["retry_pending"],
        json!(true)
    );
    eventually("the retry to stop", || {
        h.runtime.retry_status("alerts")["retry_pending"] == json!(false)
    })
    .await?;

    assert_eq!(
        h.ledger.connects(),
        1,
        "the disabled channel was not reconnected"
    );
    let fields = h.runtime.runtime_fields("alerts");
    assert_eq!(fields["init_error"], json!("HTTP 500"));
    assert_eq!(fields["retry_attempts"], json!(0));
    assert_eq!(fields["active"], json!(false));
    Ok(())
}

/// Start activates each enabled channel and leaves `gobby_chat` rows, disabled rows and
/// rows whose `enabled` is NULL alone.
#[tokio::test]
async fn start_activates_only_enabled_adapter_channels() -> Result<()> {
    let Some(h) = Harness::open(slow(), vec![]).await? else {
        return Ok(());
    };
    h.channel("alerts", FAKE, Some(true)).await?;
    h.channel("web", "gobby_chat", Some(true)).await?;
    h.channel("off", FAKE, Some(false)).await?;
    h.channel("unset", FAKE, None).await?;

    h.runtime.start().await?;

    assert!(h.runtime.is_active("alerts"));
    for name in ["web", "off", "unset"] {
        assert_eq!(
            h.runtime.runtime_fields(name),
            object(json!({
                "active": false,
                "init_error": null,
                "retry_pending": false,
                "retry_attempts": 0,
                "next_retry_at": null,
            })),
            "{name}"
        );
    }
    assert_eq!(h.asked(), [FAKE]);
    assert_eq!(h.ledger.connects(), 1);
    let unset = h.runtime.channel_status("unset").await?;
    assert_eq!(unset["enabled"], json!(false), "NULL reads as disabled");
    Ok(())
}

/// A name no channel has answers `not_found`.
#[tokio::test]
async fn an_unknown_name_is_not_found() -> Result<()> {
    let Some(h) = Harness::open(slow(), vec![]).await? else {
        return Ok(());
    };
    assert_eq!(
        h.runtime.channel_status("missing").await?,
        object(json!({"name": "missing", "status": "not_found", "active": false}))
    );
    Ok(())
}

/// Stop cancels every retry, stops every poll, disconnects every adapter and clears the
/// runtime state.
#[tokio::test]
async fn stop_disconnects_everything() -> Result<()> {
    let Some(h) = Harness::open(
        slow(),
        vec![
            (None, Ok(())),
            (None, Ok(())),
            fail(AdapterError::Transient("HTTP 504".into())),
        ],
    )
    .await?
    else {
        return Ok(());
    };
    let one = h.channel("one", FAKE, Some(true)).await?;
    let two = h.channel("two", FAKE, Some(true)).await?;
    let three = h.channel("three", FAKE, Some(true)).await?;
    assert!(h.runtime.activate_or_retry(&one).await);
    assert!(h.runtime.activate_or_retry(&two).await);
    assert!(!h.runtime.activate_or_retry(&three).await);
    assert_eq!(
        h.runtime.retry_status("three")["retry_pending"],
        json!(true)
    );
    assert_eq!(h.ledger.disconnects(), 1);
    let poller = Arc::new(FakeAdapter {
        ledger: Arc::clone(&h.ledger),
    });
    assert!(h.polling.start_polling("one", poller, None));

    h.runtime.stop().await;
    assert!(!h.polling.is_polling("one"), "stop ends every poll");

    for name in ["one", "two", "three"] {
        assert_eq!(
            h.runtime.runtime_fields(name),
            object(json!({
                "active": false,
                "init_error": null,
                "retry_pending": false,
                "retry_attempts": 0,
                "next_retry_at": null,
            })),
            "{name}"
        );
    }
    assert_eq!(
        h.ledger.disconnects(),
        3,
        "both connected adapters shut down"
    );
    Ok(())
}
