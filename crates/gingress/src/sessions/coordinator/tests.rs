use std::{
    sync::Mutex,
    task::Poll,
    time::{Duration, SystemTime},
};

use gobby_workflows::event::HookEventType;
use tokio::sync::oneshot;

use super::*;
use crate::sessions::test_support::{EXTERNAL, HUB, OTHER, event, poll_once, ready, row};

const LIVE: &[&str] = &[
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

#[derive(Debug, PartialEq, Eq)]
enum TranscriptCall {
    List(Vec<String>, usize),
    Register(String, String, String),
}

struct TranscriptOwner {
    result: Result<Vec<LiveTranscript>, DispatchError>,
    calls: Mutex<Vec<TranscriptCall>>,
}

impl TranscriptRegistration for TranscriptOwner {
    fn list_live<'a>(
        &'a self,
        statuses: &'a [&'a str],
        limit: usize,
    ) -> BoxFut<'a, Result<Vec<LiveTranscript>, DispatchError>> {
        self.calls.lock().unwrap().push(TranscriptCall::List(
            statuses.iter().map(|status| (*status).into()).collect(),
            limit,
        ));
        Box::pin(async { self.result.clone() })
    }

    fn register_transcript<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.calls.lock().unwrap().push(TranscriptCall::Register(
            session_id.into(),
            path.into(),
            source.into(),
        ));
        Box::pin(async move {
            if session_id == "stale" {
                Err(DispatchError::SeamUnavailable)
            } else {
                Ok(())
            }
        })
    }
}

fn transcript(
    id: &str,
    machine: Option<&str>,
    path: Option<&str>,
    source: Option<&str>,
) -> LiveTranscript {
    LiveTranscript {
        id: id.into(),
        machine_id: machine.map(str::to_owned),
        path: path.map(str::to_owned),
        source: source.map(str::to_owned),
    }
}

#[test]
fn coordinator_reregisters_live_local_transcripts_without_crossing_scope() {
    let coordinator = SessionCoordinator::default();
    let rows = vec![
        transcript("direct", Some(HUB), Some("/tmp/direct"), Some("codex")),
        transcript("foreign", Some(OTHER), Some("/tmp/direct"), Some("codex")),
        transcript("unowned", None, Some("/tmp/direct"), Some("codex")),
        transcript("empty-owner", Some(""), Some("/tmp/direct"), Some("codex")),
        transcript("missing", Some(HUB), None, None),
        transcript("empty", Some(HUB), Some(""), None),
        transcript("sentinel", Some(HUB), Some("missing_transcript"), None),
        transcript("stale", Some(HUB), Some("/tmp/stale"), Some("grok")),
        transcript("no-source", Some(HUB), Some("/tmp/none"), None),
        transcript("empty-source", Some(HUB), Some("/tmp/empty"), Some("")),
    ];
    let list = || TranscriptCall::List(LIVE.iter().map(|s| (*s).into()).collect(), 1000);
    let register = |id: &str, path: &str, source: &str| {
        TranscriptCall::Register(id.into(), path.into(), source.into())
    };
    let cases = [
        (
            Ok(rows),
            (
                3,
                vec![
                    list(),
                    register("direct", "/tmp/direct", "codex"),
                    register("stale", "/tmp/stale", "grok"),
                    register("no-source", "/tmp/none", "claude"),
                    register("empty-source", "/tmp/empty", "claude"),
                ],
            ),
        ),
        (Err(DispatchError::SeamUnavailable), (0, vec![list()])),
    ];
    let (actual, expected): (Vec<_>, Vec<_>) = cases
        .into_iter()
        .map(|(result, expected)| {
            let owner = TranscriptOwner {
                result,
                calls: Mutex::default(),
            };
            let count = ready(coordinator.initialize(Some(&owner), HUB));
            ((count, owner.calls.into_inner().unwrap()), expected)
        })
        .unzip();
    assert_eq!(actual, expected);
}

#[test]
fn coordinator_initialization_without_owner_born_passing() {
    assert_eq!(
        ready(SessionCoordinator::default().initialize(None, HUB)),
        0
    );
}

#[test]
fn coordinator_caches_state_and_serializes_keyed_lookup_rechecks() {
    let coordinator = SessionCoordinator::default();
    coordinator.register_session("one");
    coordinator.register_session("two");
    coordinator.register_session("one");
    let added = (
        coordinator.is_registered("one"),
        coordinator.is_registered("two"),
    );
    coordinator.unregister_session("one");
    let removed = (
        coordinator.is_registered("one"),
        coordinator.is_registered("two"),
    );
    coordinator.clear_registrations();
    let cleared = coordinator.is_registered("two");

    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(30);
    let age = Duration::from_secs(3);
    coordinator.cache_agent_message("one", "first".into(), now);
    coordinator.cache_agent_message("one", "updated".into(), now + age);
    let equal_age = coordinator.cached_message("one", now + age * 2, Some(age));
    let expired = coordinator.cached_message("one", now + age * 3, Some(age));
    let unrestricted = coordinator.cached_message("one", now + age * 3, None);
    let other = coordinator.cached_message("two", now, None);
    coordinator.clear_cached_message("one");
    let evicted = coordinator.cached_message("one", now, None);

    let calls = Mutex::new(Vec::new());
    let (release, hold) = oneshot::channel::<()>();
    let mut first = Box::pin(coordinator.lookup_after_miss(
        EXTERNAL,
        SessionSource::Codex,
        async {
            calls.lock().unwrap().push("first:recheck");
            Ok(None)
        },
        async {
            calls.lock().unwrap().push("first:uncached");
            let _ = hold.await;
            Ok(Some("created"))
        },
    ));
    let mut waiter = Box::pin(coordinator.lookup_after_miss(
        EXTERNAL,
        SessionSource::Codex,
        async {
            calls.lock().unwrap().push("waiter:recheck");
            Ok(Some("from-cache"))
        },
        async {
            calls.lock().unwrap().push("waiter:uncached");
            Ok(None)
        },
    ));
    let first_while_held = poll_once(first.as_mut());
    let waiter_while_held = poll_once(waiter.as_mut());
    let other_source = ready(Box::pin(coordinator.lookup_after_miss(
        EXTERNAL,
        SessionSource::Grok,
        async {
            calls.lock().unwrap().push("other-source:recheck");
            Ok(Some("independent"))
        },
        async { Ok(None) },
    )));
    let other_id = ready(Box::pin(coordinator.lookup_after_miss(
        "other-thread",
        SessionSource::Codex,
        async {
            calls.lock().unwrap().push("other-id:recheck");
            Ok(Some("independent"))
        },
        async { Ok(None) },
    )));
    let _ = release.send(());
    let first_done = if first_while_held.is_pending() {
        poll_once(first.as_mut())
    } else {
        first_while_held.clone()
    };
    let waiter_done = if waiter_while_held.is_pending() {
        poll_once(waiter.as_mut())
    } else {
        waiter_while_held.clone()
    };
    let trace = calls.lock().unwrap().clone();

    assert_eq!(
        (
            (added, removed, cleared),
            (equal_age, expired, unrestricted, other, evicted),
            (first_while_held, waiter_while_held, first_done, waiter_done),
            (other_source, other_id),
            trace,
        ),
        (
            ((true, true), (false, true), false),
            (
                Some("updated".into()),
                None,
                Some("updated".into()),
                None,
                None
            ),
            (
                Poll::Pending,
                Poll::Pending,
                Poll::Ready(Ok(Some("created"))),
                Poll::Ready(Ok(Some("from-cache"))),
            ),
            (Ok(Some("independent")), Ok(Some("independent"))),
            vec![
                "first:recheck",
                "first:uncached",
                "other-source:recheck",
                "other-id:recheck",
                "waiter:recheck",
            ],
        )
    );
}

#[derive(Debug, PartialEq, Eq)]
enum StartupCall {
    Read(ObservedKey),
    Register(ObservedKey, Option<StartupMark>, Option<String>),
    Delete(ObservedKey),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedKey {
    machine_id: String,
    source: SessionSource,
    external_id: String,
}

impl From<StartupKey<'_>> for ObservedKey {
    fn from(key: StartupKey<'_>) -> Self {
        Self {
            machine_id: key.machine_id.into(),
            source: key.source,
            external_id: key.external_id.into(),
        }
    }
}

struct StartupOwner {
    mark: Option<StartupMark>,
    inserted: Result<BindingRow, DispatchError>,
    deletion: Result<(), DispatchError>,
    calls: Mutex<Vec<StartupCall>>,
}

impl StartupRegistration for StartupOwner {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        self.calls
            .lock()
            .unwrap()
            .push(StartupCall::Read(key.into()));
        Box::pin(async { Ok(self.mark) })
    }

    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        event: &'a HookEvent,
        mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        self.calls.lock().unwrap().push(StartupCall::Register(
            key.into(),
            mark,
            event.machine_id.clone(),
        ));
        Box::pin(async { self.inserted.clone() })
    }

    fn delete_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        self.calls
            .lock()
            .unwrap()
            .push(StartupCall::Delete(key.into()));
        Box::pin(async { self.deletion.clone() })
    }
}

#[test]
fn startup_mark_is_consumed_only_after_durable_owned_registration() {
    let event = event(HookEventType::BeforeAgent, SessionSource::Codex);
    let key = ObservedKey::from(StartupKey {
        machine_id: HUB,
        source: SessionSource::Codex,
        external_id: EXTERNAL,
    });
    let mark = Some(StartupMark { cli_pid: Some(701) });
    let failed = Err(DispatchError::SeamUnavailable);
    let cases = [
        (
            "success",
            mark,
            Ok(row(HUB)),
            Ok(()),
            Ok(Some(row(HUB))),
            true,
        ),
        (
            "delete failure",
            mark,
            Ok(row(HUB)),
            Err(DispatchError::SeamUnavailable),
            Ok(Some(row(HUB))),
            true,
        ),
        (
            "registration failed",
            mark,
            failed.clone(),
            Ok(()),
            Err(DispatchError::SeamUnavailable),
            false,
        ),
        (
            "registration returned foreign row",
            mark,
            Ok(row(OTHER)),
            Ok(()),
            Ok(None),
            false,
        ),
        (
            "no mark",
            None,
            Ok(row(HUB)),
            Ok(()),
            Ok(Some(row(HUB))),
            false,
        ),
    ];
    let (actual, expected): (Vec<_>, Vec<_>) = cases
        .into_iter()
        .map(|(name, mark, inserted, deletion, expected, consume)| {
            let owner = StartupOwner {
                mark,
                inserted,
                deletion,
                calls: Mutex::default(),
            };
            let result = ready(register_startup(&owner, &event, EpochScope::Local, HUB));
            let mut calls = vec![
                StartupCall::Read(key.clone()),
                StartupCall::Register(key.clone(), mark, Some(OTHER.into())),
            ];
            if consume {
                calls.push(StartupCall::Delete(key.clone()));
            }
            (
                (name, result, owner.calls.into_inner().unwrap()),
                (name, expected, calls),
            )
        })
        .unzip();
    assert_eq!(actual, expected);
}
