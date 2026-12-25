use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_agents::turn::{TurnEvidence, provider_failure::ProviderFailure};
use gobby_core::{
    comms_mirror_read::{CommsReadError, Read, TranscriptDelivery, Unbound},
    route_family::BoxFut,
    voice::VoiceError,
};
use gobby_workflows::event::{
    HookEvent, HookEventType, HookResponse, SessionSource, TurnDisposition, WaitResolution,
};
use serde_json::{Map, Value, json};
use tracing_subscriber::layer::{Context, SubscriberExt};

use super::*;
use crate::hook_handlers::stop::{
    EndTurn, FailureState, FailureTransition, RecoveryAttempt, StopPorts, WakeOutcome, stop,
};

const SESSION: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);

/// Both reads, answering for `owner` only.
struct Listeners {
    owner: Uuid,
    telegram: Result<bool, CommsReadError>,
    voice: bool,
    calls: Mutex<Vec<(&'static str, String)>>,
}

impl Listeners {
    fn new(owner: Uuid, telegram: Result<bool, CommsReadError>, voice: bool) -> Self {
        Self {
            owner,
            telegram,
            voice,
            calls: Mutex::default(),
        }
    }

    fn record(&self, read: &'static str, session: &str) -> bool {
        self.calls.lock().unwrap().push((read, session.to_owned()));
        session == self.owner.to_string()
    }

    async fn resolve(&self, session: Uuid) -> MirrorTargets {
        resolve_mirror_targets(self, self, session).await
    }
}

impl CommsMirrorRead for Listeners {
    fn has_transcript_mirror_attachment<'a>(&'a self, session_id: &'a str) -> Read<'a, bool> {
        let owned = self.record("telegram", session_id);
        Box::pin(async move { self.telegram.clone().map(|attached| attached && owned) })
    }

    fn transcript_delivery<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
    ) -> Read<'a, Option<TranscriptDelivery>> {
        Box::pin(async { Err(CommsReadError::SeamUnavailable) })
    }
}

impl AttachedVoice for Listeners {
    fn is_voice_mode(&self, session_id: &str) -> bool {
        self.record("voice", session_id) && self.voice
    }

    fn feed_attached_session<'a>(
        &'a self,
        _session_id: &'a str,
        _message: &'a Map<String, Value>,
        _complete: bool,
    ) -> BoxFut<'a, Result<(), VoiceError>> {
        unreachable!("the resolver feeds no speech")
    }
}

#[tokio::test]
async fn each_read_is_asked_once_and_answers_independently() {
    for (telegram, voice) in [(true, true), (true, false), (false, true), (false, false)] {
        let listeners = Listeners::new(SESSION, Ok(telegram), voice);
        assert_eq!(
            listeners.resolve(SESSION).await,
            MirrorTargets { telegram, voice }
        );
        let mut calls = listeners.calls.into_inner().unwrap();
        calls.sort();
        assert_eq!(
            calls,
            [
                ("telegram", SESSION.to_string()),
                ("voice", SESSION.to_string())
            ],
            "telegram {telegram}, voice {voice}"
        );
    }
}

#[derive(Clone, Default)]
struct EventCount(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EventCount {
    fn on_event(&self, _event: &tracing::Event<'_>, _context: Context<'_, S>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn a_failed_telegram_read_counts_as_attached_without_a_log_line() {
    let events = EventCount::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::Registry::default().with(events.clone()),
    );
    for voice in [true, false] {
        let expected = MirrorTargets {
            telegram: true,
            voice,
        };
        let failed = Err(CommsReadError::Failed("fixture failure".into()));
        let listeners = Listeners::new(SESSION, failed, voice);
        assert_eq!(listeners.resolve(SESSION).await, expected, "failed");
        assert_eq!(
            resolve_mirror_targets(&Unbound, &listeners, SESSION).await,
            expected,
            "unbound"
        );
    }
    assert_eq!(events.0.load(Ordering::Relaxed), 0);
    tracing::trace!("control");
    assert_eq!(events.0.load(Ordering::Relaxed), 1, "the capture works");
}

#[tokio::test]
async fn another_sessions_attachment_and_voice_have_no_effect() {
    let listeners = Listeners::new(OTHER, Ok(true), true);
    assert_eq!(listeners.resolve(SESSION).await, MirrorTargets::default());
    assert_eq!(
        listeners.resolve(OTHER).await,
        MirrorTargets {
            telegram: true,
            voice: true
        }
    );
}

/// Stop ports holding a resolved value; status and recovery work are out of reach.
struct Ports {
    targets: MirrorTargets,
    calls: Mutex<Vec<String>>,
}

impl Ports {
    fn done(&self, call: String) -> BoxFut<'_, anyhow::Result<()>> {
        self.calls.lock().unwrap().push(call);
        Box::pin(async { Ok(()) })
    }
}

impl StopPorts for Ports {
    fn admitted_session(&self) -> Option<Uuid> {
        Some(SESSION)
    }
    fn has_turn_lifecycle(&self) -> bool {
        false
    }
    fn suppress_stop_status(&self, _: Uuid) -> bool {
        true
    }
    fn apply_stop_debug_echo(&self, _: &mut HookResponse) {}
    fn complete_turn<'a>(
        &'a self,
        session: Uuid,
        expected: Option<&'a str>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        if self.targets.telegram || self.targets.voice {
            self.done(format!("complete {session} {expected:?}"))
        } else {
            Box::pin(async { Ok(()) })
        }
    }
    fn end_turn(
        &self,
        _: Uuid,
        _: TurnDisposition,
        _: TurnEvidence,
    ) -> BoxFut<'_, anyhow::Result<EndTurn>> {
        unreachable!()
    }
    fn record_queued_submit(&self, _: Uuid, _: DateTime<Utc>) -> BoxFut<'_, anyhow::Result<()>> {
        unreachable!()
    }
    fn close_composer_wait(&self, _: Uuid, _: WaitResolution) -> BoxFut<'_, anyhow::Result<()>> {
        unreachable!()
    }
    fn retire_hook_effects(&self, _: Uuid) -> BoxFut<'_, anyhow::Result<()>> {
        self.done("retire".into())
    }
    fn schedule_staged_handoff<'a>(
        &'a self,
        _: Uuid,
        _: &'a HookEvent,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.done("handoff".into())
    }
    fn block_composer(&self, _: Uuid) -> BoxFut<'_, anyhow::Result<()>> {
        unreachable!()
    }
    fn record_provider_failure<'a>(
        &'a self,
        _: Uuid,
        _: ProviderFailure<'a>,
        _: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<FailureTransition>> {
        unreachable!()
    }
    fn schedule_recovery(&self, _: RecoveryAttempt, _: Duration) -> BoxFut<'_, anyhow::Result<()>> {
        unreachable!()
    }
    fn current_provider_failure(
        &self,
        _: Uuid,
    ) -> BoxFut<'_, anyhow::Result<Option<FailureState>>> {
        unreachable!()
    }
    fn wake_provider_recovery<'a>(
        &'a self,
        _: RecoveryAttempt,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, anyhow::Result<WakeOutcome>> {
        unreachable!()
    }
    fn block_provider_failure(&self, _: RecoveryAttempt) -> BoxFut<'_, anyhow::Result<()>> {
        unreachable!()
    }
}

#[tokio::test]
async fn stop_completes_the_turn_after_a_failed_telegram_read() {
    let voice = Listeners::new(SESSION, Ok(false), false);
    let targets = resolve_mirror_targets(&Unbound, &voice, SESSION).await;
    assert!(targets.telegram);
    assert!(!targets.voice);
    assert_stop_completes(targets).await;
}

#[tokio::test]
async fn stop_completes_the_turn_for_a_voice_only_target() {
    let listeners = Listeners::new(SESSION, Ok(false), true);
    let targets = listeners.resolve(SESSION).await;
    assert!(!targets.telegram);
    assert!(targets.voice);
    assert_stop_completes(targets).await;
}

async fn assert_stop_completes(targets: MirrorTargets) {
    let ports = Ports {
        targets,
        calls: Mutex::default(),
    };
    let mut event = HookEvent {
        event_type: HookEventType::Stop,
        session_id: "fixture-session".into(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        machine_id: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        cwd: None,
        data: Default::default(),
        metadata: Default::default(),
        lifecycle: Default::default(),
    };
    event.lifecycle.turn_disposition = TurnDisposition::Completed;
    event
        .data
        .insert("last_assistant_message".into(), json!("final text"));

    assert!(stop(&mut event, &ports).await.is_ok());
    assert_eq!(
        ports.calls.into_inner().unwrap(),
        [
            format!("complete {SESSION} {:?}", Some("final text")),
            "retire".into(),
            "handoff".into()
        ]
    );
}
