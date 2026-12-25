//! The native polling manager keeps Python's poll loop
//! (`src/gobby/communications/polling.py:23-152`): poll, store, acknowledge what was
//! stored, let the operator drain run on an empty poll, wait the interval, and back off from
//! five seconds, doubling up to five minutes, while polls fail. The adapter and the sink are
//! fakes that report each call as an event; every test runs on paused tokio time, so a gap
//! between two polls is exact.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_comms::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::{
    DEFAULT_POLL_INTERVAL, InboundSink, MIN_POLL_INTERVAL, PollingManager, SinkError,
};
use gobby_comms::runtime::RetryPolicy;
use gobby_core::route_family::BoxFut;
use serde_json::Map;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{Instant, timeout};

/// What the fakes saw, in order. Messages are named by their content.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Polled {
        channel: &'static str,
        at: Instant,
    },
    Stored {
        channel: String,
        received: Vec<String>,
        stored: Vec<String>,
    },
    SinkFailed {
        channel: String,
    },
    Acknowledged {
        channel: &'static str,
        stored: Vec<String>,
    },
    Idle {
        channel: String,
    },
}

/// One scripted poll: messages, a failure, or a poll that never answers.
enum Step {
    Give(Vec<&'static str>),
    Fail(AdapterError),
    Hang,
}

struct FakeAdapter {
    channel: &'static str,
    script: Mutex<VecDeque<Step>>,
    events: UnboundedSender<Event>,
}

impl FakeAdapter {
    fn new(channel: &'static str, script: Vec<Step>, events: &UnboundedSender<Event>) -> Arc<Self> {
        Arc::new(Self {
            channel,
            script: Mutex::new(script.into()),
            events: events.clone(),
        })
    }
}

fn message(content: &str) -> InboundMessage {
    InboundMessage {
        content: content.to_owned(),
        content_type: "text".to_owned(),
        platform_message_id: Some(format!("id-{content}")),
        platform_thread_id: None,
        platform_destination: "chat-1".to_owned(),
        sender: None,
        attachments: Vec::new(),
        metadata: Map::new(),
    }
}

fn contents(messages: &[InboundMessage]) -> Vec<String> {
    messages
        .iter()
        .map(|message| message.content.clone())
        .collect()
}

impl ChannelAdapter for FakeAdapter {
    fn supports_webhooks(&self) -> bool {
        false
    }

    fn supports_polling(&self) -> bool {
        true
    }

    fn connect<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async move {
            if !matches!(delivery, InboundDelivery::Poll) {
                return Err(AdapterError::Unsupported);
            }
            drop(self.events.send(Event::Polled {
                channel: self.channel,
                at: Instant::now(),
            }));
            let step = self
                .script
                .lock()
                .map(|mut script| script.pop_front())
                .unwrap_or_default();
            match step.unwrap_or(Step::Give(Vec::new())) {
                Step::Give(messages) => Ok(messages.into_iter().map(message).collect()),
                Step::Fail(error) => Err(error),
                Step::Hang => std::future::pending().await,
            }
        })
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            drop(self.events.send(Event::Acknowledged {
                channel: self.channel,
                stored: contents(stored),
            }));
            Ok(())
        })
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

/// Stores the first message of each poll, or fails while its failure count lasts.
struct FakeSink {
    events: UnboundedSender<Event>,
    keep_first: bool,
    failures: Mutex<usize>,
}

impl FakeSink {
    fn new(events: &UnboundedSender<Event>, keep_first: bool, failures: usize) -> Arc<Self> {
        Arc::new(Self {
            events: events.clone(),
            keep_first,
            failures: Mutex::new(failures),
        })
    }
}

impl InboundSink for FakeSink {
    fn handle_inbound<'a>(
        &'a self,
        channel_name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async move {
            let fail = self.failures.lock().is_ok_and(|mut left| {
                let fail = *left > 0;
                *left = left.saturating_sub(1);
                fail
            });
            if fail {
                drop(self.events.send(Event::SinkFailed {
                    channel: channel_name.to_owned(),
                }));
                return Err("the hub refused the write".into());
            }
            let stored: Vec<InboundMessage> = if self.keep_first {
                messages.iter().take(1).cloned().collect()
            } else {
                Vec::new()
            };
            drop(self.events.send(Event::Stored {
                channel: channel_name.to_owned(),
                received: contents(&messages),
                stored: contents(&stored),
            }));
            Ok(stored)
        })
    }

    fn idle<'a>(&'a self, channel_name: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async move {
            drop(self.events.send(Event::Idle {
                channel: channel_name.to_owned(),
            }));
            Ok(())
        })
    }
}

struct Harness {
    events: UnboundedSender<Event>,
    seen: UnboundedReceiver<Event>,
    manager: PollingManager,
}

impl Harness {
    fn new(keep_first: bool, sink_failures: usize) -> Self {
        let (events, seen) = unbounded_channel();
        let sink = FakeSink::new(&events, keep_first, sink_failures);
        let manager = PollingManager::new(sink, DEFAULT_POLL_INTERVAL, RetryPolicy::default());
        Self {
            events,
            seen,
            manager,
        }
    }

    fn adapter(&self, channel: &'static str, script: Vec<Step>) -> Arc<dyn ChannelAdapter> {
        FakeAdapter::new(channel, script, &self.events)
    }

    /// The next event, waiting up to an hour of paused time.
    async fn next(&mut self) -> Option<Event> {
        timeout(Duration::from_secs(3_600), self.seen.recv())
            .await
            .ok()
            .flatten()
    }

    /// The time of the next poll, skipping the events in between.
    async fn next_poll(&mut self) -> Option<Instant> {
        while let Some(event) = self.next().await {
            if let Event::Polled { at, .. } = event {
                return Some(at);
            }
        }
        None
    }
}

fn seconds(gap: Duration) -> u64 {
    gap.as_secs()
}

#[test]
fn the_default_interval_is_pythons() {
    assert_eq!(DEFAULT_POLL_INTERVAL, Duration::from_secs(30));
    assert_eq!(
        RetryPolicy::default(),
        RetryPolicy {
            base: Duration::from_secs(5),
            max: Duration::from_secs(300),
        }
    );
}

/// A poll's messages go to the sink, and the adapter acknowledges only the ones the sink
/// stored. An empty poll lets the sink drain the operator's messages instead.
#[tokio::test(start_paused = true)]
async fn a_poll_stores_its_messages_and_acknowledges_the_stored_ones() {
    let mut h = Harness::new(true, 0);
    let adapter = h.adapter("alerts", vec![Step::Give(vec!["first", "second"])]);
    assert!(h.manager.start_polling("alerts", adapter, None));
    assert!(h.manager.is_polling("alerts"));

    let Some(Event::Polled { at: started, .. }) = h.next().await else {
        panic!("the loop polls at once");
    };
    assert_eq!(
        h.next().await,
        Some(Event::Stored {
            channel: "alerts".into(),
            received: vec!["first".into(), "second".into()],
            stored: vec!["first".into()],
        })
    );
    assert_eq!(
        h.next().await,
        Some(Event::Acknowledged {
            channel: "alerts",
            stored: vec!["first".into()],
        })
    );
    assert_eq!(
        h.next().await,
        Some(Event::Polled {
            channel: "alerts",
            at: started + DEFAULT_POLL_INTERVAL,
        }),
        "the next poll waits the default interval"
    );
    assert_eq!(
        h.next().await,
        Some(Event::Idle {
            channel: "alerts".into()
        })
    );
    h.manager.stop_all().await;
}

/// A poll whose messages the sink stored none of acknowledges nothing.
#[tokio::test(start_paused = true)]
async fn nothing_stored_means_nothing_acknowledged() {
    let mut h = Harness::new(false, 0);
    let adapter = h.adapter("alerts", vec![Step::Give(vec!["duplicate"])]);
    assert!(h.manager.start_polling("alerts", adapter, None));

    assert!(matches!(h.next().await, Some(Event::Polled { .. })));
    assert_eq!(
        h.next().await,
        Some(Event::Stored {
            channel: "alerts".into(),
            received: vec!["duplicate".into()],
            stored: Vec::new(),
        })
    );
    assert!(
        matches!(h.next().await, Some(Event::Polled { .. })),
        "the next event is the next poll, with no acknowledgement"
    );
    h.manager.stop_all().await;
}

#[tokio::test(start_paused = true)]
async fn a_channel_interval_replaces_the_default() {
    let mut h = Harness::new(true, 0);
    let adapter = h.adapter("alerts", Vec::new());
    assert!(
        h.manager
            .start_polling("alerts", adapter, Some(Duration::from_secs(7)))
    );

    let mut polls = Vec::new();
    for _ in 0..3 {
        polls.push(h.next_poll().await);
    }
    let polls: Vec<Instant> = polls.into_iter().flatten().collect();
    let gaps: Vec<u64> = polls
        .windows(2)
        .map(|pair| seconds(pair[1] - pair[0]))
        .collect();
    assert_eq!(gaps, vec![7, 7]);
    h.manager.stop_all().await;
}

/// A zero interval cannot poll without pause: it is raised to one second.
#[tokio::test(start_paused = true)]
async fn a_zero_interval_polls_once_a_second() {
    assert_eq!(MIN_POLL_INTERVAL, Duration::from_secs(1));
    let mut h = Harness::new(true, 0);
    let adapter = h.adapter("alerts", Vec::new());
    assert!(
        h.manager
            .start_polling("alerts", adapter, Some(Duration::ZERO))
    );

    let mut polls = Vec::new();
    for _ in 0..3 {
        polls.push(h.next_poll().await);
    }
    let polls: Vec<Instant> = polls.into_iter().flatten().collect();
    let gaps: Vec<Duration> = polls.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(gaps, vec![MIN_POLL_INTERVAL, MIN_POLL_INTERVAL]);
    h.manager.stop_all().await;
}

/// Starting a channel that already polls keeps its one loop.
#[tokio::test(start_paused = true)]
async fn a_second_start_keeps_the_running_loop() {
    let mut h = Harness::new(true, 0);
    let first = h.adapter("alerts", Vec::new());
    let second = h.adapter("alerts", Vec::new());
    assert!(h.manager.start_polling("alerts", first, None));
    assert!(!h.manager.start_polling("alerts", second, None));
    assert!(h.manager.is_polling("alerts"));

    let one = h.next_poll().await;
    let two = h.next_poll().await;
    let (Some(one), Some(two)) = (one, two) else {
        panic!("the loop keeps polling");
    };
    assert_eq!(two - one, DEFAULT_POLL_INTERVAL, "one loop, not two");
    h.manager.stop_all().await;
}

/// Failed polls wait 5, 10, 20 ... seconds, capped at 300; a poll that succeeds waits the
/// interval and resets the backoff. A failure of any kind backs off.
#[tokio::test(start_paused = true)]
async fn failures_back_off_doubling_to_the_cap_and_a_success_resets_it() {
    let mut h = Harness::new(true, 0);
    let mut script: Vec<Step> = (0..8)
        .map(|attempt| {
            Step::Fail(if attempt % 2 == 0 {
                AdapterError::Transient("HTTP 503".into())
            } else {
                AdapterError::Platform("HTTP 400".into())
            })
        })
        .collect();
    script.push(Step::Give(Vec::new()));
    script.push(Step::Fail(AdapterError::Transient("timed out".into())));
    script.push(Step::Give(Vec::new()));
    let adapter = h.adapter("alerts", script);
    assert!(h.manager.start_polling("alerts", adapter, None));

    let mut polls = Vec::new();
    for _ in 0..11 {
        polls.push(h.next_poll().await);
    }
    let polls: Vec<Instant> = polls.into_iter().flatten().collect();
    let gaps: Vec<u64> = polls
        .windows(2)
        .map(|pair| seconds(pair[1] - pair[0]))
        .collect();
    assert_eq!(gaps, vec![5, 10, 20, 40, 80, 160, 300, 300, 30, 5]);
    h.manager.stop_all().await;
}

/// A sink that fails backs the poll off and acknowledges nothing; the next poll stores and
/// acknowledges.
#[tokio::test(start_paused = true)]
async fn a_sink_failure_backs_off_without_acknowledging() {
    let mut h = Harness::new(true, 1);
    let adapter = h.adapter(
        "alerts",
        vec![Step::Give(vec!["kept"]), Step::Give(vec!["kept"])],
    );
    assert!(h.manager.start_polling("alerts", adapter, None));

    let Some(Event::Polled { at: started, .. }) = h.next().await else {
        panic!("the loop polls at once");
    };
    assert_eq!(
        h.next().await,
        Some(Event::SinkFailed {
            channel: "alerts".into()
        })
    );
    assert_eq!(
        h.next().await,
        Some(Event::Polled {
            channel: "alerts",
            at: started + Duration::from_secs(5),
        })
    );
    assert!(matches!(h.next().await, Some(Event::Stored { .. })));
    assert_eq!(
        h.next().await,
        Some(Event::Acknowledged {
            channel: "alerts",
            stored: vec!["kept".into()],
        })
    );
    h.manager.stop_all().await;
}

#[tokio::test(start_paused = true)]
async fn stop_polling_ends_one_loop_and_stop_all_ends_the_rest() {
    let mut h = Harness::new(true, 0);
    assert!(!h.manager.is_polling("one"), "nothing polls before a start");
    let one = h.adapter("one", Vec::new());
    let two = h.adapter("two", Vec::new());
    assert!(h.manager.start_polling("one", one, None));
    assert!(h.manager.start_polling("two", two, None));
    assert!(h.next_poll().await.is_some());
    assert!(h.next_poll().await.is_some());

    h.manager.stop_polling("one").await;
    assert!(!h.manager.is_polling("one"));
    assert!(h.manager.is_polling("two"));

    h.manager.stop_all().await;
    assert!(!h.manager.is_polling("two"));
    while let Some(event) = h.next().await {
        assert!(
            !matches!(event, Event::Polled { .. }),
            "no poll after stop: {event:?}"
        );
    }
}

/// Stopping a channel whose poll never answers cancels the poll and returns.
#[tokio::test(start_paused = true)]
async fn stop_cancels_a_poll_in_flight() {
    let mut h = Harness::new(true, 0);
    let adapter = h.adapter("alerts", vec![Step::Hang]);
    assert!(h.manager.start_polling("alerts", adapter, None));
    assert!(h.next_poll().await.is_some());

    let stopped = timeout(Duration::from_secs(60), h.manager.stop_polling("alerts")).await;
    assert!(stopped.is_ok(), "stop returns while the poll hangs");
    assert!(!h.manager.is_polling("alerts"));
    assert!(
        h.manager
            .start_polling("alerts", h.adapter("alerts", Vec::new()), None)
    );
    assert!(h.next_poll().await.is_some(), "the channel can poll again");
    h.manager.stop_all().await;
}
