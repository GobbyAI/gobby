//! The native channel runtime keeps Python's adapter runtime state
//! (`src/gobby/communications/lifecycle.py`): which channel is active, why one failed to
//! connect, the activation retry and its backoff, and the channel status. The adapters are
//! fakes with scripted connect results; the channel rows live in an isolated run database.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::{DEFAULT_POLL_INTERVAL, InboundSink, PollingManager, SinkError};
use gobby_comms::runtime::{
    ActivationError, ActiveChannels, AdapterFactory, ChannelRuntime, Gate, INIT_ERROR_MAX_CHARS,
    RetryPolicy,
};
use gobby_comms::store;
use gobby_core::redaction::TRUNCATION_MARKER;
use gobby_core::route_family::BoxFut;
use hub::Fixture;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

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

    /// Rename the stored row only, as a change that has committed but not reached the runtime.
    async fn rename(&self, channel: &ChannelConfig, name: &str) -> Result<ChannelConfig> {
        self.db
            .client
            .execute(
                "UPDATE comms_channels SET name = $1 WHERE id = $2",
                &[&name, &channel.id],
            )
            .await
            .context("rename a channel")?;
        store::channel_by_name(&self.db.pool, name)
            .await?
            .context("the renamed channel reads back")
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

#[tokio::test]
async fn a_replacement_can_activate_under_the_old_name_of_a_renamed_channel() -> Result<()> {
    let h = Harness::open(slow(), vec![])
        .await?
        .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let original = h.channel("alerts", FAKE, Some(true)).await?;
    h.runtime.activate(&original).await?;

    let updated =
        h.db.client
            .execute(
                "UPDATE comms_channels SET name = $1 WHERE id = $2",
                &[&"renamed", &original.id],
            )
            .await?;
    assert_eq!(updated, 1);
    let renamed = store::channel_by_name(&h.db.pool, "renamed")
        .await?
        .context("committed rename is visible")?;
    let replacement = h.channel("alerts", FAKE, Some(true)).await?;

    let activated = h.runtime.activate_or_retry(&replacement).await;
    let before_deactivation = h
        .runtime
        .active_channel("alerts")
        .map(|entry| entry.config.id);
    h.runtime.deactivate("alerts", Some(&original)).await;
    let after_deactivation = h
        .runtime
        .active_channel("alerts")
        .map(|entry| entry.config.id);
    let renamed_active = h.runtime.activate_or_retry(&renamed).await;
    let renamed_id = h
        .runtime
        .active_channel("renamed")
        .map(|entry| entry.config.id);
    h.runtime.stop().await;

    assert!(activated);
    assert_eq!(before_deactivation, Some(replacement.id));
    assert_eq!(after_deactivation, Some(replacement.id));
    assert!(renamed_active);
    assert_eq!(renamed_id, Some(original.id));
    Ok(())
}

#[tokio::test]
async fn late_deactivation_of_a_deleted_channel_preserves_the_replacement_poll() -> Result<()> {
    let h = Harness::open(slow(), vec![])
        .await?
        .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let original = h.channel("alerts", FAKE, Some(true)).await?;
    h.runtime.activate(&original).await?;

    let deleted =
        h.db.client
            .execute("DELETE FROM comms_channels WHERE id = $1", &[&original.id])
            .await?;
    assert_eq!(deleted, 1);
    let replacement = h.channel("alerts", FAKE, Some(true)).await?;
    h.runtime.activate(&replacement).await?;
    let poller = Arc::new(FakeAdapter {
        ledger: Arc::clone(&h.ledger),
    });
    assert!(h.polling.start_polling("alerts", poller, None));

    h.runtime.deactivate("alerts", Some(&original)).await;
    let polling = h.polling.is_polling("alerts");
    let active_id = h
        .runtime
        .active_channel("alerts")
        .map(|entry| entry.config.id);
    h.runtime.stop().await;

    assert!(polling, "the replacement still polls under the reused name");
    assert_eq!(active_id, Some(replacement.id));
    Ok(())
}

#[tokio::test]
async fn late_deactivation_does_not_cancel_a_replacement_channels_retry() -> Result<()> {
    let h = Harness::open(
        slow(),
        vec![
            fail(AdapterError::Transient("original offline".into())),
            fail(AdapterError::Transient("replacement offline".into())),
        ],
    )
    .await?
    .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let original = h.channel("alerts", FAKE, Some(true)).await?;
    assert!(!h.runtime.activate_or_retry(&original).await);
    assert_eq!(h.runtime.retry_status("alerts")["retry_pending"], true);

    let updated =
        h.db.client
            .execute(
                "UPDATE comms_channels SET name = $1 WHERE id = $2",
                &[&"renamed", &original.id],
            )
            .await?;
    assert_eq!(updated, 1);
    let replacement = h.channel("alerts", FAKE, Some(true)).await?;
    assert!(!h.runtime.activate_or_retry(&replacement).await);
    let connects = h.ledger.connects();
    h.runtime.deactivate("alerts", Some(&original)).await;
    let replacement_retry = h.runtime.retry_status("alerts");
    h.runtime.deactivate("alerts", Some(&replacement)).await;
    let stopped_retry = h.runtime.retry_status("alerts");
    h.runtime.stop().await;

    assert_eq!(connects, 2, "the replacement got its own first attempt");
    assert_eq!(replacement_retry["retry_pending"], true);
    assert_eq!(replacement_retry["retry_attempts"], 1);
    assert_eq!(stopped_retry["retry_pending"], false);
    Ok(())
}

/// The old channel's retry is inside `connect` when the replacement schedules its own retry
/// under the same name. Stopping still waits for the old attempt and shuts its adapter down.
#[tokio::test]
async fn stop_waits_for_a_replaced_channels_retry_still_connecting() -> Result<()> {
    let gate = Arc::new(Notify::new());
    let h = Harness::open(
        policy(20, 40),
        vec![
            fail(AdapterError::Transient("original offline".into())),
            (Some(Arc::clone(&gate)), Ok(())),
            fail(AdapterError::Transient("replacement offline".into())),
        ],
    )
    .await?
    .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let original = h.channel("alerts", FAKE, Some(true)).await?;
    assert!(!h.runtime.activate_or_retry(&original).await);
    eventually("the original's retry to connect", || {
        h.ledger.connects() == 2
    })
    .await?;
    h.rename(&original, "renamed").await?;
    let replacement = h.channel("alerts", FAKE, Some(true)).await?;
    assert!(!h.runtime.activate_or_retry(&replacement).await);
    assert!(
        h.ledger.connects() >= 3,
        "the replacement got its own first attempt"
    );

    let mut stopping = {
        let runtime = h.runtime.clone();
        tokio::spawn(async move { runtime.stop().await })
    };
    let waited = tokio::time::timeout(Duration::from_millis(300), &mut stopping)
        .await
        .is_err();
    gate.notify_one();
    assert!(waited, "the stop waits for the original's connect");
    stopping.await?;
    assert_eq!(
        h.ledger.disconnects(),
        h.ledger.connects(),
        "every adapter that started to connect is shut down"
    );
    Ok(())
}

/// The original takes its old name back from a replacement while its own superseded retry is
/// still inside `connect`. That retry can no longer activate it, so the original connects anew,
/// and the old retry's end leaves the new one in place.
#[tokio::test]
async fn a_channel_that_takes_its_name_back_connects_past_its_superseded_retry() -> Result<()> {
    let (superseded, current) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let h = Harness::open(
        policy(20, 40),
        vec![
            fail(AdapterError::Transient("original offline".into())),
            (Some(Arc::clone(&superseded)), Ok(())),
            (None, Ok(())),
            fail(AdapterError::Transient("original still offline".into())),
            (Some(Arc::clone(&current)), Ok(())),
        ],
    )
    .await?
    .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let original = h.channel("alerts", FAKE, Some(true)).await?;
    assert!(!h.runtime.activate_or_retry(&original).await);
    eventually("the original's retry to connect", || {
        h.ledger.connects() == 2
    })
    .await?;
    h.rename(&original, "parked").await?;
    let replacement = h.channel("alerts", FAKE, Some(true)).await?;
    assert!(h.runtime.activate_or_retry(&replacement).await);
    h.rename(&replacement, "moved").await?;
    let original = h.rename(&original, "alerts").await?;

    assert!(!h.runtime.activate_or_retry(&original).await);
    assert!(
        h.ledger.connects() >= 4,
        "the original connects under its own name again"
    );
    eventually("the original's new retry to connect", || {
        h.ledger.connects() == 5
    })
    .await?;
    superseded.notify_one();
    // The two failed connects are already shut down; the superseded one makes three.
    eventually("the superseded retry to end", || {
        h.ledger.disconnects() == 3
    })
    .await?;
    let retry = h.runtime.retry_status("alerts");
    assert_eq!(retry["retry_pending"], true, "the new retry stays");
    current.notify_one();
    eventually("the new retry to activate the original", || {
        let active = h.runtime.active_channel("alerts");
        active.is_some_and(|entry| entry.config.id == original.id)
    })
    .await?;
    h.runtime.stop().await;

    assert_eq!(
        h.ledger.disconnects(),
        h.ledger.connects(),
        "every adapter that started to connect is shut down"
    );
    Ok(())
}

/// A renamed channel is deactivated under its new name while its runtime entries still sit
/// under the old one. Its adapter, poll, retry and connect all end.
#[tokio::test]
async fn deactivation_under_the_new_name_ends_what_runs_under_the_old_name() -> Result<()> {
    let gate = Arc::new(Notify::new());
    let h = Harness::open(
        slow(),
        vec![
            (None, Ok(())),
            fail(AdapterError::Transient("offline".into())),
            (Some(Arc::clone(&gate)), Ok(())),
        ],
    )
    .await?
    .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let active = h.channel("active", FAKE, Some(true)).await?;
    h.runtime.activate(&active).await?;
    let poller = Arc::new(FakeAdapter {
        ledger: Arc::clone(&h.ledger),
    });
    assert!(h.polling.start_polling("active", poller, None));
    let retrying = h.channel("retrying", FAKE, Some(true)).await?;
    assert!(!h.runtime.activate_or_retry(&retrying).await);
    let connecting = h.channel("connecting", FAKE, Some(true)).await?;
    let connect = {
        let (runtime, channel) = (h.runtime.clone(), connecting.clone());
        tokio::spawn(async move { runtime.activate(&channel).await })
    };
    eventually("the connect to start", || h.ledger.connects() == 3).await?;

    for channel in [&active, &retrying, &connecting] {
        let renamed = h.rename(channel, &format!("{}-new", channel.name)).await?;
        h.runtime.deactivate(&renamed.name, Some(&renamed)).await;
    }
    gate.notify_one();
    let connected = connect.await?;
    let still_active = h.runtime.is_active("active");
    let still_polling = h.polling.is_polling("active");
    let retry = h.runtime.runtime_fields("retrying");
    h.runtime.stop().await;

    assert!(!still_active, "the adapter under the old name is retired");
    assert!(!still_polling, "the poll under the old name is stopped");
    assert_eq!(retry["retry_pending"], json!(false));
    assert_eq!(retry["init_error"], json!(null));
    assert_eq!(connected, Err(ActivationError::Superseded));
    Ok(())
}

/// The replacement failed under the reused name; the old channel's late deactivation leaves
/// that error in place.
#[tokio::test]
async fn late_deactivation_keeps_the_replacements_init_error() -> Result<()> {
    let h = Harness::open(
        slow(),
        vec![
            (None, Ok(())),
            fail(AdapterError::Config("replacement refused".into())),
        ],
    )
    .await?
    .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let original = h.channel("alerts", FAKE, Some(true)).await?;
    h.runtime.activate(&original).await?;
    h.rename(&original, "renamed").await?;
    let replacement = h.channel("alerts", FAKE, Some(true)).await?;
    h.runtime.activate_or_retry(&replacement).await;

    h.runtime.deactivate("alerts", Some(&original)).await;
    let late = h.runtime.runtime_fields("alerts");
    h.runtime.deactivate("alerts", Some(&replacement)).await;
    let own = h.runtime.runtime_fields("alerts");
    h.runtime.stop().await;

    assert_eq!(late["init_error"], json!("replacement refused"));
    assert_eq!(late["active"], json!(false), "the old adapter is retired");
    assert_eq!(own["init_error"], json!(null));
    Ok(())
}

/// The old channel's late deactivation lands while the replacement is still connecting; the
/// replacement goes on to become active.
#[tokio::test]
async fn late_deactivation_lets_a_replacement_finish_connecting() -> Result<()> {
    let gate = Arc::new(Notify::new());
    let h = Harness::open(
        slow(),
        vec![(None, Ok(())), (Some(Arc::clone(&gate)), Ok(()))],
    )
    .await?
    .context("this case needs the isolated test hub: set DATABASE_URL to it")?;
    let original = h.channel("alerts", FAKE, Some(true)).await?;
    h.runtime.activate(&original).await?;
    h.rename(&original, "renamed").await?;
    let replacement = h.channel("alerts", FAKE, Some(true)).await?;
    let connect = {
        let (runtime, channel) = (h.runtime.clone(), replacement.clone());
        tokio::spawn(async move { runtime.activate(&channel).await })
    };
    eventually("the replacement to connect", || h.ledger.connects() == 2).await?;

    h.runtime.deactivate("alerts", Some(&original)).await;
    let retired = !h.runtime.is_active("alerts");
    gate.notify_one();
    let connected = connect.await?;
    let active = h
        .runtime
        .active_channel("alerts")
        .map(|entry| entry.config.id);
    h.runtime.stop().await;

    assert!(retired, "the old adapter is retired at once");
    assert_eq!(connected, Ok(()));
    assert_eq!(active, Some(replacement.id));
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

// Generation lifecycle witnesses (RT.1-RT.7): every connected generation owns a job, its
// retirement is a barrier that drains, joins and disconnects, and no successor starts
// before every earlier generation of the name has finished.

/// The bound on every event wait in the generation rows.
const WAIT: Duration = Duration::from_secs(10);
/// RT.7: how long the successor may run while the late barrier is held.
const SUCCESSOR_WINDOW: Duration = Duration::from_millis(200);

/// What the generation adapters did, in order, with the scripted holds they wait on.
/// Events: `connect N`, `connect N done`, `runner N`, `job N start`, `job N end`,
/// `published`, `disconnect N start`, `disconnect N end`, then `disconnect N ok|err`.
#[derive(Default)]
struct Journal {
    events: Mutex<Vec<String>>,
    changed: Notify,
    /// One scripted connect per adapter number.
    connects: Mutex<HashMap<usize, Step>>,
    /// Scripted disconnects per adapter number; an empty script answers `Ok` at once.
    disconnects: Mutex<HashMap<usize, VecDeque<Step>>>,
    /// Holds for successive `published` hooks; an empty queue does not hold.
    published: Mutex<VecDeque<Arc<Notify>>>,
    /// The adapter number whose runner hook panics after connect; 0 for none.
    panic_runner: AtomicUsize,
}

impl Journal {
    fn record(&self, event: String) {
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
        self.changed.notify_waiters();
    }

    fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }

    fn saw(&self, event: &str) -> bool {
        self.events().iter().any(|seen| seen == event)
    }

    fn count(&self, event: &str) -> usize {
        self.events().iter().filter(|seen| *seen == event).count()
    }

    /// Both events happened, and the first `first` precedes the first `second`.
    fn before(&self, first: &str, second: &str) -> bool {
        let events = self.events();
        let at = |event: &str| events.iter().position(|seen| seen == event);
        matches!((at(first), at(second)), (Some(a), Some(b)) if a < b)
    }

    /// Waits, without polling, until `event` has been recorded.
    async fn until(&self, event: &str, what: &str) -> Result<()> {
        let wait = async {
            loop {
                let mut changed = std::pin::pin!(self.changed.notified());
                changed.as_mut().enable();
                if self.saw(event) {
                    return;
                }
                changed.await;
            }
        };
        tokio::time::timeout(WAIT, wait)
            .await
            .map_err(|_| anyhow!("timed out waiting for {what} ({event})"))
    }
}

/// Records the end of a job when its future is dropped: aborted, joined or never spawned.
struct JobEnd {
    id: usize,
    journal: Arc<Journal>,
}

impl Drop for JobEnd {
    fn drop(&mut self) {
        self.journal.record(format!("job {} end", self.id));
    }
}

/// The `N`th adapter a generation factory built.
struct GenerationAdapter {
    id: usize,
    journal: Arc<Journal>,
}

impl ChannelAdapter for GenerationAdapter {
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
            let id = self.id;
            self.journal.record(format!("connect {id}"));
            let step = self
                .journal
                .connects
                .lock()
                .ok()
                .and_then(|mut connects| connects.remove(&id));
            let (hold, result) = step.unwrap_or((None, Ok(())));
            if let Some(hold) = hold {
                hold.notified().await;
            }
            self.journal.record(format!("connect {id} done"));
            result
        })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async move {
            let id = self.id;
            self.journal.record(format!("disconnect {id} start"));
            let step = self
                .journal
                .disconnects
                .lock()
                .ok()
                .and_then(|mut disconnects| disconnects.get_mut(&id)?.pop_front());
            let (hold, result) = step.unwrap_or((None, Ok(())));
            if let Some(hold) = hold {
                hold.notified().await;
            }
            self.journal.record(format!("disconnect {id} end"));
            let outcome = if result.is_ok() { "ok" } else { "err" };
            self.journal.record(format!("disconnect {id} {outcome}"));
            result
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

/// Builds numbered adapters, holds `published` hooks on request, and gives every connected
/// adapter a job that records its start and end and otherwise runs until it is aborted.
struct GenerationFactory {
    journal: Arc<Journal>,
    built: Mutex<Vec<Arc<dyn ChannelAdapter>>>,
}

impl GenerationFactory {
    fn number(&self, adapter: &Arc<dyn ChannelAdapter>) -> Option<usize> {
        let built = self.built.lock().ok()?;
        built
            .iter()
            .position(|known| Arc::ptr_eq(known, adapter))
            .map(|index| index + 1)
    }
}

impl AdapterFactory for GenerationFactory {
    fn adapter(&self, channel_type: &str) -> Option<Arc<dyn ChannelAdapter>> {
        if channel_type != FAKE {
            return None;
        }
        let mut built = self.built.lock().ok()?;
        let adapter: Arc<dyn ChannelAdapter> = Arc::new(GenerationAdapter {
            id: built.len() + 1,
            journal: Arc::clone(&self.journal),
        });
        built.push(Arc::clone(&adapter));
        Some(adapter)
    }

    fn published<'a>(&'a self, _channel: &'a ChannelConfig) -> BoxFut<'a, ()> {
        let hold = self
            .journal
            .published
            .lock()
            .ok()
            .and_then(|mut holds| holds.pop_front());
        Box::pin(async move {
            self.journal.record("published".to_owned());
            if let Some(hold) = hold {
                hold.notified().await;
            }
        })
    }

    fn runner(
        &self,
        adapter: &Arc<dyn ChannelAdapter>,
        _channel: &ChannelConfig,
        _gate: &Arc<Gate>,
    ) -> Option<BoxFut<'static, ()>> {
        let id = self.number(adapter)?;
        self.journal.record(format!("runner {id}"));
        if self.journal.panic_runner.load(Ordering::SeqCst) == id {
            panic!("synthetic runner hook panic after connect {id}");
        }
        let journal = Arc::clone(&self.journal);
        let end = JobEnd {
            id,
            journal: Arc::clone(&journal),
        };
        Some(Box::pin(async move {
            let _end = end;
            journal.record(format!("job {id} start"));
            std::future::pending::<()>().await;
        }))
    }
}

/// A runtime over the generation factory and an isolated run database.
struct Rig {
    db: Fixture,
    journal: Arc<Journal>,
    runtime: ChannelRuntime,
}

impl Rig {
    /// The isolated test hub is mandatory for the RT rows: a missing hub fails the row.
    async fn open() -> Result<Self> {
        let db = Fixture::open()
            .await?
            .context("RT rows require the isolated test hub; none is configured")?;
        let journal = Arc::new(Journal::default());
        let factory = Arc::new(GenerationFactory {
            journal: Arc::clone(&journal),
            built: Mutex::default(),
        });
        let polling = Arc::new(PollingManager::new(
            Arc::new(NoInbound),
            DEFAULT_POLL_INTERVAL,
            RetryPolicy::default(),
        ));
        let runtime = ChannelRuntime::new(
            Arc::clone(&db.pool),
            factory as Arc<dyn AdapterFactory>,
            Arc::new(NoSecrets),
            slow(),
            polling,
        );
        Ok(Self {
            db,
            journal,
            runtime,
        })
    }

    /// Insert an enabled `fake` channel row and read it back through the store.
    async fn channel(&self, name: &str) -> Result<ChannelConfig> {
        self.db
            .client
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
                 VALUES (gen_random_uuid(), $1, $2, true, '{}'::jsonb)",
                &[&FAKE, &name],
            )
            .await
            .context("insert a channel")?;
        store::channel_by_name(&self.db.pool, name)
            .await?
            .context("the inserted channel reads back")
    }

    /// Adapter `id`'s connect waits until the returned hold is released.
    fn hold_connect(&self, id: usize) -> Arc<Notify> {
        let hold = Arc::new(Notify::new());
        if let Ok(mut connects) = self.journal.connects.lock() {
            connects.insert(id, (Some(Arc::clone(&hold)), Ok(())));
        }
        hold
    }

    /// Adapter `id`'s successive disconnects follow `script`.
    fn script_disconnect(&self, id: usize, script: Vec<Step>) {
        if let Ok(mut disconnects) = self.journal.disconnects.lock() {
            disconnects.entry(id).or_default().extend(script);
        }
    }

    /// Adapter `id`'s next disconnect succeeds once the returned hold is released.
    fn hold_disconnect(&self, id: usize) -> Arc<Notify> {
        let hold = Arc::new(Notify::new());
        self.script_disconnect(id, vec![(Some(Arc::clone(&hold)), Ok(()))]);
        hold
    }

    /// The next `published` hook waits until the returned hold is released.
    fn hold_published(&self) -> Arc<Notify> {
        let hold = Arc::new(Notify::new());
        if let Ok(mut holds) = self.journal.published.lock() {
            holds.push_back(Arc::clone(&hold));
        }
        hold
    }

    fn spawn_activate(&self, channel: &ChannelConfig) -> JoinHandle<Result<(), ActivationError>> {
        let runtime = self.runtime.clone();
        let channel = channel.clone();
        tokio::spawn(async move { runtime.activate(&channel).await })
    }

    /// Spawns `channel`'s activation and counts each poll of it that returns once the journal
    /// already holds `after`: an explicit signal that the activation ran after that event,
    /// which a JoinHandle that merely stays pending does not give.
    fn spawn_counted(
        &self,
        channel: &ChannelConfig,
        after: &'static str,
    ) -> (JoinHandle<Result<(), ActivationError>>, Arc<AtomicUsize>) {
        let runtime = self.runtime.clone();
        let channel = channel.clone();
        let journal = Arc::clone(&self.journal);
        let polls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&polls);
        let task = tokio::spawn(async move {
            let mut activation = std::pin::pin!(runtime.activate(&channel));
            std::future::poll_fn(|context| {
                let polled = activation.as_mut().poll(context);
                if journal.saw(after) {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
                polled
            })
            .await
        });
        (task, polls)
    }

    fn spawn_deactivate(&self, name: &str) -> JoinHandle<()> {
        let runtime = self.runtime.clone();
        let name = name.to_owned();
        tokio::spawn(async move { runtime.deactivate(&name, None).await })
    }

    async fn until(&self, event: &str, what: &str) -> Result<()> {
        self.journal.until(event, what).await
    }

    fn saw(&self, event: &str) -> bool {
        self.journal.saw(event)
    }

    fn before(&self, first: &str, second: &str) -> bool {
        self.journal.before(first, second)
    }
}

/// Cancels a spawned call and waits for it to finish, whether it was cancelled or had
/// already returned.
async fn cancel<T>(task: JoinHandle<T>) -> Result<()> {
    task.abort();
    let _ = tokio::time::timeout(WAIT, task).await?;
    Ok(())
}

/// RT.1: an activation cancelled after its connect succeeded, while it waits for the
/// transition lock, still disconnects its adapter, and no job ever starts for it.
#[tokio::test]
async fn cancelled_activation_after_connect_disconnects_without_a_job() -> Result<()> {
    let rig = Rig::open().await?;
    let other = rig.channel("other").await?;
    let alerts = rig.channel("alerts").await?;
    rig.runtime.activate(&other).await?;
    let release_other = rig.hold_disconnect(1);
    let connected = rig.hold_connect(2);

    let activating = rig.spawn_activate(&alerts);
    rig.until("connect 2", "the activation to start connecting")
        .await?;
    let deactivating = rig.spawn_deactivate("other");
    rig.until(
        "disconnect 1 start",
        "the deactivation to hold the transition lock in its teardown",
    )
    .await?;
    connected.notify_one();
    rig.until("connect 2 done", "the connect to succeed")
        .await?;
    activating.abort();
    let cancelled = tokio::time::timeout(WAIT, activating).await?;
    ensure!(
        cancelled.is_err_and(|error| error.is_cancelled()),
        "the activation was still waiting for the transition lock when it was cancelled"
    );
    release_other.notify_one();
    tokio::time::timeout(WAIT, deactivating).await??;

    rig.until(
        "disconnect 2 end",
        "the cancelled activation's connected adapter to disconnect",
    )
    .await?;
    ensure!(
        !rig.saw("job 2 start"),
        "no job ever started for the cancelled activation"
    );
    ensure!(!rig.runtime.is_active("alerts"), "nothing was published");

    tokio::time::timeout(WAIT, rig.runtime.activate(&alerts)).await??;
    rig.until("job 3 start", "the successor's job to start")
        .await?;
    ensure!(
        rig.before("disconnect 2 end", "job 3 start"),
        "the cancelled generation disconnected before the successor's job started"
    );
    Ok(())
}

/// RT.2: a publication dropped in its `published` hook retires its generation, and a
/// replacement right after it starts its job only once the old job is joined and the old
/// adapter has disconnected.
#[tokio::test]
async fn dropped_publication_then_replacement_joins_the_old_job_first() -> Result<()> {
    let rig = Rig::open().await?;
    let alerts = rig.channel("alerts").await?;
    let hook = rig.hold_published();

    let first = rig.spawn_activate(&alerts);
    rig.until("published", "the publication hook to be entered")
        .await?;
    rig.until("job 1 start", "the published generation's job to start")
        .await?;
    first.abort();
    let cancelled = tokio::time::timeout(WAIT, first).await?;
    ensure!(
        cancelled.is_err_and(|error| error.is_cancelled()),
        "the publication was dropped inside its hook"
    );
    drop(hook);

    tokio::time::timeout(WAIT, rig.runtime.activate(&alerts)).await??;
    rig.until("job 2 start", "the replacement's job to start")
        .await?;
    ensure!(
        rig.before("job 1 end", "disconnect 1 start"),
        "the dropped generation's job was joined before its adapter disconnected"
    );
    ensure!(
        rig.before("disconnect 1 end", "job 2 start"),
        "the old job was joined and the old adapter disconnected before the new job started"
    );
    ensure!(
        rig.runtime.is_active("alerts"),
        "the replacement is published"
    );
    Ok(())
}

/// RT.3: an ordinary replacement and `stop` each join the generation's job before its
/// adapter disconnects, and return only after that disconnect.
#[tokio::test]
async fn replacement_and_stop_join_jobs_before_disconnect() -> Result<()> {
    let rig = Rig::open().await?;
    let alerts = rig.channel("alerts").await?;
    rig.runtime.activate(&alerts).await?;
    rig.until("job 1 start", "the published generation's job to start")
        .await?;

    tokio::time::timeout(WAIT, rig.runtime.activate(&alerts)).await??;
    ensure!(
        rig.saw("disconnect 1 end"),
        "the replacement returned only after the old adapter disconnected"
    );
    ensure!(
        rig.before("job 1 end", "disconnect 1 start"),
        "the replacement joined the old job before disconnecting it"
    );
    rig.until("job 2 start", "the replacement's job to start")
        .await?;
    ensure!(
        rig.before("disconnect 1 end", "job 2 start"),
        "the new job started after the old generation finished"
    );

    tokio::time::timeout(WAIT, rig.runtime.stop()).await?;
    ensure!(
        rig.saw("disconnect 2 end"),
        "stop returned only after the last adapter disconnected"
    );
    ensure!(
        rig.before("job 2 end", "disconnect 2 start"),
        "stop joined the job before disconnecting its adapter"
    );
    ensure!(!rig.runtime.is_active("alerts"), "nothing stays active");
    Ok(())
}

/// Which waiter on a retirement RT.4 cancels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cancelled {
    /// A deactivation, once the held disconnect has been entered.
    Deactivation,
    /// An ordinary replacement, once the held disconnect has been entered.
    Replacement,
    /// A replacement whose drain is held by an outstanding admission.
    DrainingReplacement,
}

/// RT.4: cancelling the waiter of a retirement keeps its barrier. The retirement still
/// finishes after its hold is released, and a same-name activation that follows at once
/// starts its job only after the old job is joined and the old disconnect completed.
#[tokio::test]
async fn cancelled_retirement_keeps_its_barrier() -> Result<()> {
    for case in [
        Cancelled::Deactivation,
        Cancelled::Replacement,
        Cancelled::DrainingReplacement,
    ] {
        cancelled_retirement(case).await?;
    }
    Ok(())
}

async fn cancelled_retirement(case: Cancelled) -> Result<()> {
    let rig = Rig::open().await?;
    let alerts = rig.channel("alerts").await?;
    rig.runtime.activate(&alerts).await?;

    let mut admission = None;
    let release = match case {
        Cancelled::Deactivation => {
            let release = rig.hold_disconnect(1);
            let deactivating = rig.spawn_deactivate("alerts");
            rig.until("disconnect 1 start", "the held disconnect to be entered")
                .await?;
            cancel(deactivating).await?;
            Some(release)
        }
        Cancelled::Replacement => {
            let release = rig.hold_disconnect(1);
            let replacing = rig.spawn_activate(&alerts);
            rig.until("disconnect 1 start", "the held disconnect to be entered")
                .await?;
            cancel(replacing).await?;
            Some(release)
        }
        Cancelled::DrainingReplacement => {
            let (_, gate) = rig
                .runtime
                .admitting_channel("alerts")
                .context("the published generation admits")?;
            let held = gate.admit().context("the open gate admits")?;
            let replacing = rig.spawn_activate(&alerts);
            rig.until("connect 2 done", "the replacement to connect")
                .await?;
            ensure!(
                gate.draining(),
                "the replacement's retirement waits on the held admission ({case:?})"
            );
            cancel(replacing).await?;
            admission = Some(held);
            None
        }
    };
    let successor_id = if case == Cancelled::Deactivation {
        2
    } else {
        3
    };

    let successor = rig.spawn_activate(&alerts);
    if let Some(release) = release {
        release.notify_one();
    }
    drop(admission);
    rig.until(
        "disconnect 1 end",
        "old disconnect completed before successor start",
    )
    .await?;
    tokio::time::timeout(WAIT, successor).await???;
    let start = format!("job {successor_id} start");
    rig.until(&start, "the successor's job to start").await?;
    ensure!(
        rig.before("disconnect 1 end", &start),
        "old disconnect completed before successor start ({case:?})"
    );
    ensure!(
        rig.before("job 1 end", "disconnect 1 start"),
        "the old job was joined before its disconnect ({case:?})"
    );
    if case != Cancelled::Deactivation {
        rig.until(
            "disconnect 2 end",
            "the cancelled replacement's adapter to disconnect",
        )
        .await?;
        ensure!(
            rig.before("disconnect 2 end", &start),
            "the cancelled replacement finished before the successor's job started ({case:?})"
        );
    }
    ensure!(
        rig.runtime.is_active("alerts"),
        "the successor is published"
    );
    Ok(())
}

/// RT.5: retirement closes the generation's gate in the section that removes it, and
/// drains admitted writes before it joins the job and disconnects. An unadmitted
/// retirement has nothing to drain and goes straight to its disconnect.
#[tokio::test]
async fn retirement_closes_admission_and_drains_admitted_writes() -> Result<()> {
    let rig = Rig::open().await?;
    let alerts = rig.channel("alerts").await?;
    rig.runtime.activate(&alerts).await?;
    let (captured, gate) = rig
        .runtime
        .admitting_channel("alerts")
        .context("the published generation admits")?;
    ensure!(
        captured.config.id == alerts.id,
        "the capture is this channel"
    );
    let admission = gate.admit().context("the open gate admits")?;

    let deactivating = rig.spawn_deactivate("alerts");
    eventually("the deactivation to remove the channel", || {
        !rig.runtime.is_active("alerts")
    })
    .await?;
    ensure!(gate.admit().is_none(), "admit after removal is None");
    ensure!(gate.draining(), "the closed gate drains the held admission");
    ensure!(
        !rig.saw("job 1 end") && !rig.saw("disconnect 1 start"),
        "neither the job join nor the disconnect runs while the admission is held"
    );

    drop(admission);
    tokio::time::timeout(WAIT, deactivating).await??;
    ensure!(
        rig.before("job 1 end", "disconnect 1 end"),
        "the job was joined before the adapter disconnected"
    );
    ensure!(!gate.draining(), "nothing is left to drain");
    ensure!(gate.admit().is_none(), "the retired gate stays closed");

    let quiet = rig.channel("quiet").await?;
    rig.runtime.activate(&quiet).await?;
    let (_, quiet_gate) = rig
        .runtime
        .admitting_channel("quiet")
        .context("the second generation admits")?;
    let release = rig.hold_disconnect(2);
    let retiring_quiet = rig.spawn_deactivate("quiet");
    rig.until(
        "disconnect 2 start",
        "the unadmitted retirement to reach its disconnect",
    )
    .await?;
    ensure!(
        quiet_gate.admit().is_none(),
        "the unadmitted retirement's gate refuses once its channel is removed"
    );
    ensure!(!quiet_gate.draining(), "no admission was ever taken");
    release.notify_one();
    tokio::time::timeout(WAIT, retiring_quiet).await??;
    Ok(())
}

/// RT.6: a teardown that fails keeps the successor out. Each activation reruns the failed
/// teardown once; while it fails again the activation is refused with fixed text and no
/// successor runner starts, and once it succeeds the successor activates.
#[tokio::test]
async fn failed_teardown_keeps_the_successor_out_until_a_rerun_succeeds() -> Result<()> {
    let rig = Rig::open().await?;
    let alerts = rig.channel("alerts").await?;
    rig.runtime.activate(&alerts).await?;
    let failure = || fail(AdapterError::Transient("scripted teardown failure".into()));
    rig.script_disconnect(1, vec![failure(), failure(), (None, Ok(()))]);
    tokio::time::timeout(WAIT, rig.runtime.deactivate("alerts", None)).await?;
    ensure!(!rig.runtime.is_active("alerts"), "the channel was removed");

    let refused = tokio::time::timeout(WAIT, rig.runtime.activate(&alerts)).await?;
    assert_eq!(
        refused,
        Err(ActivationError::Adapter(AdapterError::Transient(
            "previous channel generation did not shut down".into()
        ))),
        "successor refused while the previous generation's teardown keeps failing"
    );
    assert_eq!(
        rig.journal.count("disconnect 1 err"),
        2,
        "the initial teardown and its rerun both failed before the refusal"
    );
    ensure!(
        !rig.runtime.is_active("alerts"),
        "the refused successor is not published"
    );
    ensure!(!rig.saw("job 2 start"), "no successor runner started");
    rig.until(
        "disconnect 2 end",
        "the refused successor's connection to be released",
    )
    .await?;

    tokio::time::timeout(WAIT, rig.runtime.activate(&alerts)).await??;
    assert_eq!(
        rig.journal.count("disconnect 1 ok"),
        1,
        "the second rerun succeeded"
    );
    ensure!(
        rig.runtime.is_active("alerts"),
        "the successor is published"
    );
    rig.until("job 3 start", "the successor's job to start")
        .await?;
    ensure!(
        rig.before("disconnect 1 ok", "job 3 start"),
        "the successor started only after the teardown succeeded"
    );
    assert_eq!(
        rig.journal.count("job 1 end"),
        1,
        "the job ended exactly once"
    );
    ensure!(
        rig.before("job 1 end", "disconnect 1 start"),
        "the job ended before the first disconnect, so reruns never re-join it"
    );
    Ok(())
}

/// RT.7: a retirement registered while a replacement already waits on an earlier barrier is
/// still seen at the replacement's insertion. The late barrier comes from a concurrent
/// same-name activation that connected after the replacement superseded it: its connected
/// adapter retires through its guard, with no transition lock.
#[tokio::test]
async fn retirement_registered_after_the_wait_is_seen_at_insertion() -> Result<()> {
    let rig = Rig::open().await?;
    let alerts = rig.channel("alerts").await?;
    rig.runtime.activate(&alerts).await?;
    let release_first = rig.hold_disconnect(1);
    let release_late = rig.hold_disconnect(2);
    let late_connect = rig.hold_connect(2);
    let concurrent = ChannelConfig {
        id: Uuid::new_v4(),
        ..alerts.clone()
    };

    let late = rig.spawn_activate(&concurrent);
    rig.until("connect 2", "the concurrent activation to start connecting")
        .await?;
    let (mut replacing, polls) = rig.spawn_counted(&alerts, "disconnect 1 end");
    rig.until(
        "disconnect 1 start",
        "the replacement to wait on the first generation's teardown",
    )
    .await?;
    late_connect.notify_one();
    rig.until("connect 2 done", "the superseded activation to connect")
        .await?;
    cancel(late).await?;
    release_first.notify_one();
    rig.until(
        "disconnect 1 end",
        "the first generation's teardown to complete",
    )
    .await?;
    // Amendment 12 (A18 H5): the successor runs past the first barrier while the late one is
    // held, an explicit poll that returned after "disconnect 1 end". Only then is it polled
    // for a bounded window, and it must still be pending.
    eventually(
        "the replacement to run again after the first barrier completed",
        || polls.load(Ordering::SeqCst) > 0,
    )
    .await?;
    ensure!(
        tokio::time::timeout(SUCCESSOR_WINDOW, &mut replacing)
            .await
            .is_err(),
        "the replacement finished while the late barrier was held"
    );
    ensure!(
        !rig.runtime.is_active("alerts"),
        "no insert before the late barrier"
    );
    ensure!(
        !rig.saw("job 3 start"),
        "no successor job before the late barrier"
    );

    release_late.notify_one();
    tokio::time::timeout(WAIT, replacing).await???;
    ensure!(
        rig.runtime.is_active("alerts"),
        "the replacement is published"
    );
    rig.until("job 3 start", "the replacement's job to start")
        .await?;
    ensure!(
        rig.before("disconnect 2 end", "job 3 start"),
        "the late barrier completed before the replacement's job started"
    );
    ensure!(
        rig.before("disconnect 1 end", "job 3 start"),
        "the first barrier completed before the replacement's job started"
    );
    Ok(())
}

/// RT.8 (A18 H3): a runner hook that panics after connect still retires the connected
/// generation, because the guard is armed before the hook runs. Its held disconnect is a
/// barrier: a successor requested meanwhile connects and runs, but starts no job and is not
/// published until that disconnect completes. No job ever starts for the panicked generation.
#[tokio::test]
async fn a_runner_hook_panic_after_connect_still_retires_the_generation() -> Result<()> {
    let rig = Rig::open().await?;
    let alerts = rig.channel("alerts").await?;
    rig.journal.panic_runner.store(1, Ordering::SeqCst);
    let release_first = rig.hold_disconnect(1);

    let ended = tokio::time::timeout(WAIT, rig.spawn_activate(&alerts)).await?;
    ensure!(
        ended.is_err_and(|error| error.is_panic()),
        "the runner hook's panic after connect unwound the activation"
    );
    ensure!(
        rig.before("connect 1 done", "runner 1"),
        "the runner hook ran after the connect succeeded"
    );
    rig.until(
        "disconnect 1 start",
        "the panicked activation's connected adapter to start disconnecting",
    )
    .await?;

    rig.journal.panic_runner.store(0, Ordering::SeqCst);
    let mut successor = rig.spawn_activate(&alerts);
    rig.until("connect 2 done", "the successor to run and connect")
        .await?;
    ensure!(
        tokio::time::timeout(SUCCESSOR_WINDOW, &mut successor)
            .await
            .is_err(),
        "the successor finished while the panicked generation's disconnect was held"
    );
    ensure!(
        !rig.saw("job 2 start"),
        "no successor job while the panicked generation's disconnect is held"
    );
    ensure!(
        !rig.runtime.is_active("alerts"),
        "nothing is published while the panicked generation's disconnect is held"
    );

    release_first.notify_one();
    tokio::time::timeout(WAIT, successor).await???;
    rig.until("job 2 start", "the successor's job to start")
        .await?;
    ensure!(
        rig.before("disconnect 1 end", "job 2 start"),
        "the panicked generation disconnected before the successor's job started"
    );
    ensure!(
        !rig.saw("job 1 start"),
        "no job ever started for the panicked generation"
    );
    Ok(())
}
