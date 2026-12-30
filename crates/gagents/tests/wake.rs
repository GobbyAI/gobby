use std::sync::Mutex;

use chrono::{DateTime, Utc};
use gobby_agents::host::{
    AttentionHost, ComposerActivity, ComposerState, ForegroundProcess, GuardedWake, NodeComposer,
    WakeEffect, WakeRoute, WakeState, WakeTerminal, WakeWrite,
};
use gobby_agents::messaging::wake::{
    LiveWake, LiveWakeDispatcher, WAKE_PROMPT, WakeMethod, WakeRequest, WebChatWake,
};
use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};
use uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(1);
const SENT_AT: DateTime<Utc> = DateTime::UNIX_EPOCH;

#[derive(Debug, Eq, PartialEq)]
enum Call {
    ReadState(bool),
    /// A read-only state read, recorded only when `split_reads` is set.
    FreshState(bool),
    Lock,
    Probe,
    Attention(Option<String>),
    Focus,
    Foreground,
    Prompt(String),
    Enter,
    NodeReport,
    WebChat,
    Sdk(String),
    Record,
}

enum ForegroundChange {
    Active,
    HandoffAttempt,
    OpenTurn,
}

struct Facts {
    state: Option<WakeState>,
    change_on_lock: Option<&'static str>,
    route_on_lock: Option<WakeRoute>,
    foreground_change: Option<ForegroundChange>,
    activity: ComposerActivity,
    focused: bool,
    focus_hold: bool,
    foreground: ForegroundProcess,
    node: NodeComposer,
    effect: WakeEffect,
    /// Records read_state apart from wake_state.
    split_reads: bool,
    calls: Vec<Call>,
}

struct Fixture {
    session: Uuid,
    dispatcher: LiveWakeDispatcher,
    record_lock: AsyncMutex<()>,

    composer_lock: AsyncMutex<()>,
    facts: Mutex<Facts>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            session: SESSION,
            dispatcher: LiveWakeDispatcher::default(),
            record_lock: AsyncMutex::new(()),

            composer_lock: AsyncMutex::new(()),
            facts: Mutex::new(Facts {
                state: Some(WakeState {
                    status: "idle".into(),
                    route: WakeRoute::LocalTerminal("terminal".into()),
                    spawned_run_id: None,
                    pane_no_wakes: false,
                    unread: true,
                    debounced: false,
                    handoff_pending: false,
                    handoff_attempt: None,
                }),
                change_on_lock: None,
                route_on_lock: None,
                foreground_change: None,
                activity: ComposerActivity {
                    state: ComposerState::Empty,
                    blocked_reason: None,
                    open_turn_fingerprint: None,
                },
                focused: false,
                focus_hold: false,
                foreground: ForegroundProcess::AgentCli,
                node: NodeComposer::Unknown,
                effect: WakeEffect::Delivered(SENT_AT),
                split_reads: false,
                calls: Vec::new(),
            }),
        }
    }

    fn update(&self, update: impl FnOnce(&mut Facts)) {
        update(&mut self.facts.lock().unwrap());
    }

    fn calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.facts.lock().unwrap().calls)
    }

    async fn wake(&self) -> LiveWake {
        self.dispatch(WAKE_PROMPT, false, false).await
    }

    async fn release_focus(&self) -> Option<LiveWake> {
        let held = {
            let mut facts = self.facts.lock().unwrap();
            facts.focused = false;
            std::mem::take(&mut facts.focus_hold)
        };
        if held {
            Some(self.dispatch(WAKE_PROMPT, true, false).await)
        } else {
            None
        }
    }

    async fn dispatch(
        &self,
        prompt: &str,
        require_unread: bool,
        bypass_debounce: bool,
    ) -> LiveWake {
        self.dispatcher
            .dispatch(
                self,
                self,
                WakeRequest {
                    session: self.session,
                    prompt,
                    require_unread,
                    bypass_debounce,
                    expected_terminal: None,
                },
            )
            .await
            .unwrap()
    }
}

impl AttentionHost for Fixture {
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(async move {
            assert_eq!(session, self.session);
            let locked = self.composer_lock.try_lock().is_err();
            let mut facts = self.facts.lock().unwrap();
            facts.calls.push(Call::ReadState(locked));
            Ok(facts.state.clone())
        })
    }

    fn read_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        if !self.facts.lock().unwrap().split_reads {
            return self.wake_state(session);
        }
        Box::pin(async move {
            assert_eq!(session, self.session);
            let locked = self.composer_lock.try_lock().is_err();
            let mut facts = self.facts.lock().unwrap();
            facts.calls.push(Call::FreshState(locked));
            Ok(facts.state.clone())
        })
    }

    fn lock_terminal<'a>(
        &'a self,
        terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async move {
            assert_eq!(terminal_id, "terminal");
            let lock = self.composer_lock.lock().await;
            self.update(|facts| {
                facts.calls.push(Call::Lock);
                if let Some(status) = facts.change_on_lock.take() {
                    facts.state.as_mut().unwrap().status = status.into();
                }
                if let Some(route) = facts.route_on_lock.take() {
                    facts.state.as_mut().unwrap().route = route;
                }
            });
            let terminal: Box<dyn WakeTerminal> = Box::new(FixtureTerminal {
                fixture: self,
                _lock: lock,
            });
            Some(terminal)
        })
    }

    fn node_composer<'a>(&'a self, id: &'a str, machine: &'a str) -> BoxFut<'a, NodeComposer> {
        Box::pin(async move {
            assert_eq!((id, machine), ("node-terminal", "node"));
            let mut facts = self.facts.lock().unwrap();
            facts.calls.push(Call::NodeReport);
            facts.node
        })
    }

    fn wake_sdk<'a>(&'a self, session: Uuid, prompt: &'a str) -> BoxFut<'a, WakeEffect> {
        Box::pin(async move {
            assert_eq!(session, self.session);
            let mut facts = self.facts.lock().unwrap();
            facts.calls.push(Call::Sdk(prompt.into()));
            facts.effect
        })
    }

    fn record_wake(&self, session: Uuid, sent_at: DateTime<Utc>) -> BoxFut<'_, ()> {
        Box::pin(async move {
            assert_eq!((session, sent_at), (self.session, SENT_AT));
            let _record = self.record_lock.lock().await;

            self.update(|facts| {
                facts.state.as_mut().unwrap().debounced = true;
                facts.calls.push(Call::Record);
            });
        })
    }
}

impl WebChatWake for Fixture {
    fn wake_web_chat(&self, session: Uuid) -> BoxFut<'_, WakeEffect> {
        Box::pin(async move {
            assert_eq!(session, self.session);
            let mut facts = self.facts.lock().unwrap();
            facts.calls.push(Call::WebChat);
            facts.effect
        })
    }
}

struct FixtureTerminal<'a> {
    fixture: &'a Fixture,
    _lock: MutexGuard<'a, ()>,
}

impl WakeTerminal for FixtureTerminal<'_> {
    fn activity(&mut self, session: Uuid) -> BoxFut<'_, ComposerActivity> {
        Box::pin(async move {
            assert_eq!(session, SESSION);
            let mut facts = self.fixture.facts.lock().unwrap();
            facts.calls.push(Call::Probe);
            facts.activity.clone()
        })
    }

    fn sync_composer_attention<'a>(
        &'a mut self,
        session: Uuid,
        reason: Option<&'a str>,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            assert_eq!(session, SESSION);
            self.fixture
                .update(|facts| facts.calls.push(Call::Attention(reason.map(str::to_owned))));
        })
    }

    fn hold_if_focused(&mut self, session: Uuid) -> BoxFut<'_, bool> {
        Box::pin(async move {
            assert_eq!(session, SESSION);
            let mut facts = self.fixture.facts.lock().unwrap();
            facts.calls.push(Call::Focus);
            facts.focus_hold = facts.focused;
            facts.focused
        })
    }

    fn foreground(&mut self) -> BoxFut<'_, ForegroundProcess> {
        Box::pin(async {
            let mut facts = self.fixture.facts.lock().unwrap();
            facts.calls.push(Call::Foreground);
            match facts.foreground_change.take() {
                Some(ForegroundChange::Active) => {
                    facts.state.as_mut().unwrap().status = "active".into();
                }
                Some(ForegroundChange::HandoffAttempt) => {
                    facts.state.as_mut().unwrap().handoff_attempt = Some("replacement".into());
                }
                Some(ForegroundChange::OpenTurn) => {
                    facts.activity.open_turn_fingerprint = Some("open-turn".into());
                }
                None => {}
            }
            facts.foreground
        })
    }

    fn write<'a>(&'a mut self, request: GuardedWake<'a>) -> BoxFut<'a, WakeEffect> {
        Box::pin(async move {
            assert_eq!(request.session(), SESSION);
            assert!(self.fixture.composer_lock.try_lock().is_err());
            let mut facts = self.fixture.facts.lock().unwrap();
            assert_eq!(facts.calls.last(), Some(&Call::Foreground));
            let effect = match request.revalidate(facts.state.as_ref(), &facts.activity) {
                Ok(effect) => effect,
                Err(reason) => return WakeEffect::Refused(reason),
            };
            match effect {
                WakeWrite::Prompt(prompt) => facts.calls.push(Call::Prompt(prompt.into())),
                WakeWrite::EnterOnly => facts.calls.push(Call::Enter),
                WakeWrite::WipeThenPrompt { .. } => panic!("fixture has no spawned terminal"),
            }
            facts.effect
        })
    }
}

fn terminal_skip(reason: &'static str) -> LiveWake {
    LiveWake::Deferred(Some(WakeMethod::Terminal), reason)
}

fn composer_corpus() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/contracts/agents_messaging/cases/composer_gate.json"
    ))
    .unwrap()
}

fn delivery_effects(calls: &[Call]) -> Vec<&Call> {
    calls
        .iter()
        .filter(|call| {
            matches!(
                call,
                Call::Prompt(_) | Call::Enter | Call::Sdk(_) | Call::WebChat | Call::Record
            )
        })
        .collect()
}

fn assert_no_delivery(calls: &[Call]) {
    assert!(delivery_effects(calls).is_empty(), "{calls:?}");
}

#[tokio::test]
async fn wake_decisions_match_corpus() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/agents_messaging/cases/wake.json"
    ))
    .unwrap();
    let cases = corpus["cases"].as_array().unwrap();
    for (id, first_status) in [
        ("wake_active_session_waits_for_next_call", "active"),
        ("wake_protected_statuses_refused_without_write", "idle"),
        ("wake_awaiting_handoff_continuation", "awaiting_handoff"),
        ("wake_expired_not_live_and_missing_sessions", "idle"),
    ] {
        let fixture = Fixture::new();
        let case = cases.iter().find(|case| case["id"] == id).unwrap();
        assert_eq!(case["session"]["status"], first_status);
        fixture.update(|facts| facts.state.as_mut().unwrap().status = first_status.into());
        let steps = case["steps"].as_array().unwrap();
        let expected = case["expect"]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), expected.len());
        for (step, expected) in steps.iter().zip(expected) {
            match step["op"].as_str().unwrap() {
                "set_session_status" => fixture.update(|facts| {
                    facts.state.as_mut().unwrap().status = step["status"].as_str().unwrap().into();
                }),
                "dispatch_live_wake" => {
                    if step["session"].is_string() {
                        fixture.update(|facts| facts.state = None);
                    }
                    let result = fixture
                        .dispatch(WAKE_PROMPT, false, step["bypass_debounce"] == true)
                        .await;
                    let calls = fixture.calls();
                    let expected = &expected["result"];
                    match result {
                        LiveWake::Delivered(WakeMethod::Terminal) => {
                            assert_eq!(expected["delivered"], true, "{id}");
                            assert_eq!(
                                delivery_effects(&calls),
                                [&Call::Prompt(WAKE_PROMPT.into()), &Call::Record],
                                "{id}"
                            );
                        }
                        LiveWake::Deferred(method, reason) => {
                            assert_eq!(expected["skipped"], reason, "{id}");
                            assert_eq!(
                                method,
                                (expected["method"] == "next_call_context")
                                    .then_some(WakeMethod::NextCallContext)
                            );
                            assert_no_delivery(&calls);
                        }
                        LiveWake::Failed(None, reason) => {
                            assert_eq!(expected["error_code"], reason, "{id}");
                            assert_no_delivery(&calls);
                        }
                        other => panic!("{id}: unexpected wake result: {other:?}"),
                    }
                }
                "seed_terminal" | "report_composer" => {}
                op => panic!("{id}: fixture step {op} is unsupported"),
            }
        }
    }
}

#[tokio::test]
async fn confirmed_empty_and_stranded_have_distinct_effects_under_the_lock() {
    let corpus = composer_corpus();
    let cases = corpus["cases"].as_array().unwrap();
    for (id, effect, held) in [
        (
            "composer_empty_types_the_wake",
            Call::Prompt(WAKE_PROMPT.into()),
            false,
        ),
        (
            "composer_stranded_wake_submits_enter_only",
            Call::Enter,
            true,
        ),
    ] {
        let case = cases.iter().find(|case| case["id"] == id).unwrap();
        let steps = case["steps"].as_array().unwrap();
        let report = steps
            .iter()
            .find(|step| step["op"] == "report_composer")
            .unwrap();
        let fixture = Fixture::new();
        if held {
            fixture.update(|facts| {
                facts.activity.state = ComposerState::Held {
                    text: report["line"].as_str().unwrap().into(),
                    unsubmitted: report["unsubmitted"].as_bool().unwrap(),
                }
            });
        }
        assert_eq!(
            fixture.wake().await,
            LiveWake::Delivered(WakeMethod::Terminal),
            "{id}"
        );
        let calls = fixture.calls();
        assert_eq!(calls.first(), Some(&Call::ReadState(false)));
        assert_eq!(
            calls.get(1..3),
            Some([Call::Lock, Call::ReadState(true)].as_slice())
        );
        assert!(calls.contains(&Call::Probe));
        assert!(calls.contains(&Call::Focus));
        assert_eq!(delivery_effects(&calls), [&effect, &Call::Record]);
        assert!(fixture.composer_lock.try_lock().is_ok());
    }
}

#[tokio::test]
async fn drafts_unknown_composers_and_open_turns_cannot_take_input() {
    for (state, blocked_reason, turn, reason) in [
        (ComposerState::Draft, None, None, "composer_occupied"),
        (
            ComposerState::Held {
                text: "operator text".into(),
                unsubmitted: true,
            },
            None,
            None,
            "composer_unconfirmed",
        ),
        (
            ComposerState::Held {
                text: WAKE_PROMPT.into(),
                unsubmitted: false,
            },
            None,
            None,
            "composer_unconfirmed",
        ),
        (
            ComposerState::Unknown,
            Some("gap"),
            None,
            "composer_unconfirmed",
        ),
        (
            ComposerState::Empty,
            None,
            Some("open-turn"),
            "composer_unconfirmed",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.update(|facts| {
            facts.activity = ComposerActivity {
                state,
                blocked_reason: blocked_reason.map(str::to_owned),
                open_turn_fingerprint: turn.map(str::to_owned),
            }
        });
        assert_eq!(fixture.wake().await, terminal_skip(reason));
        let calls = fixture.calls();
        assert!(calls.contains(&Call::Attention(blocked_reason.map(str::to_owned))));
        assert_no_delivery(&calls);
    }
}

#[tokio::test]
async fn focus_and_foreground_gate_each_write() {
    let fixture = Fixture::new();
    fixture.update(|facts| facts.focused = true);
    assert_eq!(fixture.wake().await, terminal_skip("pane_focused"));
    assert_no_delivery(&fixture.calls());
    fixture.update(|facts| facts.focused = false);
    for (process, reason) in [
        (ForegroundProcess::BareShell, "send_keys_target_bare_shell"),
        (
            ForegroundProcess::Unconfirmed,
            "send_keys_target_unconfirmed",
        ),
    ] {
        fixture.update(|facts| facts.foreground = process);
        assert_eq!(fixture.wake().await, terminal_skip(reason));
        assert_no_delivery(&fixture.calls());
    }
    fixture.update(|facts| facts.foreground = ForegroundProcess::AgentCli);
    assert_eq!(
        fixture.wake().await,
        LiveWake::Delivered(WakeMethod::Terminal)
    );
}

#[tokio::test]
async fn a_turn_started_while_waiting_for_the_composer_lock_blocks_the_wake() {
    let fixture = Fixture::new();
    fixture.update(|facts| facts.change_on_lock = Some("active"));
    assert_eq!(
        fixture.wake().await,
        LiveWake::Deferred(Some(WakeMethod::NextCallContext), "session_active")
    );
    assert_eq!(
        fixture.calls(),
        [Call::ReadState(false), Call::Lock, Call::ReadState(true)]
    );
}

#[tokio::test]
async fn terminal_rebinding_while_waiting_for_the_lock_withholds_the_wake() {
    for route in [
        WakeRoute::LocalTerminal("other-terminal".into()),
        WakeRoute::WebChat,
    ] {
        let fixture = Fixture::new();
        fixture.update(|facts| facts.route_on_lock = Some(route));
        assert_eq!(
            fixture.wake().await,
            terminal_skip("send_keys_target_unconfirmed")
        );
        assert_eq!(
            fixture.calls(),
            [Call::ReadState(false), Call::Lock, Call::ReadState(true)]
        );
    }
}

#[tokio::test]
async fn node_report_never_authorizes_a_write() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/agents_messaging/cases/node.json"
    ))
    .unwrap();
    let cases = corpus["cases"].as_array().unwrap();
    for (id, report) in [
        (
            "node_terminal_empty_report_withheld_without_frames",
            NodeComposer::Empty,
        ),
        ("node_terminal_draft_report_occupied", NodeComposer::Draft),
        (
            "node_terminal_unknown_missing_or_stopped_report_unconfirmed",
            NodeComposer::Unknown,
        ),
    ] {
        let case = cases.iter().find(|case| case["id"] == id).unwrap();
        let fixture = Fixture::new();
        fixture.update(|facts| {
            facts.state.as_mut().unwrap().route = WakeRoute::NodeTerminal {
                id: "node-terminal".into(),
                machine_id: "node".into(),
            };
            facts.node = report;
        });
        for step in case["expect"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|step| step["op"] == "dispatch_live_wake")
        {
            let LiveWake::Deferred(Some(WakeMethod::Terminal), reason) = fixture.wake().await
            else {
                panic!("{id}: node wake must remain queued");
            };
            assert_eq!(step["result"]["skipped"], reason, "{id}");
            let calls = fixture.calls();
            assert!(calls.contains(&Call::NodeReport));
            assert!(
                calls
                    .iter()
                    .all(|call| matches!(call, Call::ReadState(false) | Call::NodeReport)),
                "{calls:?}"
            );
        }
    }
}

#[tokio::test]
async fn web_chat_wakes_use_seam() {
    let fixture = Fixture::new();
    fixture.update(|facts| {
        facts.state.as_mut().unwrap().route = WakeRoute::WebChat;
        facts.effect = WakeEffect::Failed("no_live_web_chat_session");
    });
    assert_eq!(
        fixture.wake().await,
        LiveWake::Failed(Some(WakeMethod::WebChat), "no_live_web_chat_session")
    );
    let calls = fixture.calls();
    assert_eq!(
        calls.iter().filter(|call| **call == Call::WebChat).count(),
        1
    );
    assert!(
        calls
            .iter()
            .all(|call| matches!(call, Call::ReadState(false) | Call::WebChat)),
        "{calls:?}"
    );
    fixture.update(|facts| facts.effect = WakeEffect::Delivered(SENT_AT));
    assert_eq!(
        fixture.wake().await,
        LiveWake::Delivered(WakeMethod::WebChat)
    );
    assert_eq!(fixture.calls().last(), Some(&Call::Record));
}

#[tokio::test]
async fn unread_and_debounce_controls_apply_without_retrying_indeterminate_writes() {
    let fixture = Fixture::new();
    fixture.update(|facts| facts.state.as_mut().unwrap().unread = false);
    assert_eq!(
        fixture.dispatch(WAKE_PROMPT, true, true).await,
        LiveWake::Deferred(Some(WakeMethod::NextCallContext), "mailbox_read")
    );
    assert_no_delivery(&fixture.calls());
    fixture.update(|facts| facts.state.as_mut().unwrap().debounced = true);
    assert_eq!(fixture.wake().await, terminal_skip("debounced"));
    assert_no_delivery(&fixture.calls());
    fixture.update(|facts| facts.effect = WakeEffect::Indeterminate);
    let prompt = "synthetic wake";
    assert_eq!(
        fixture.dispatch(prompt, false, true).await,
        LiveWake::Indeterminate(WakeMethod::Terminal)
    );
    let calls = fixture.calls();
    assert_eq!(delivery_effects(&calls), [&Call::Prompt(prompt.into())]);
}

#[tokio::test]
async fn sdk_wake_preserves_the_requested_prompt() {
    let fixture = Fixture::new();
    fixture.update(|facts| facts.state.as_mut().unwrap().route = WakeRoute::Sdk);
    assert_eq!(
        fixture.dispatch("synthetic wake", false, false).await,
        LiveWake::Delivered(WakeMethod::Sdk)
    );
    let calls = fixture.calls();
    assert!(calls.ends_with(&[Call::Sdk("synthetic wake".into()), Call::Record]));
    assert!(!calls.contains(&Call::Lock));
}

/// Python reports every debounced sub-agent wake without a terminal as `live_wake`
/// (wake.py:654-655), before it looks for a resumer.
#[tokio::test]
async fn debounced_sdk_route_reports_the_live_wake_method() {
    let fixture = Fixture::new();
    fixture.update(|facts| {
        let state = facts.state.as_mut().unwrap();
        state.route = WakeRoute::Sdk;
        state.debounced = true;
    });
    assert_eq!(
        fixture.wake().await,
        LiveWake::Deferred(Some(WakeMethod::LiveWake), "debounced")
    );
    let calls = fixture.calls();
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::Sdk(_) | Call::Record)),
        "{calls:?}"
    );
}

/// With no resumer, Python fails the wake with no method (wake_sdk.py:24-26), and nothing
/// records a wake.
#[tokio::test]
async fn unavailable_sdk_wake_fails_without_a_method_or_record() {
    let fixture = Fixture::new();
    fixture.update(|facts| {
        facts.state.as_mut().unwrap().route = WakeRoute::Sdk;
        facts.effect = WakeEffect::Unavailable;
    });
    assert_eq!(
        fixture.wake().await,
        LiveWake::Failed(None, "no_live_wake_channel")
    );
    let calls = fixture.calls();
    assert!(calls.contains(&Call::Sdk(WAKE_PROMPT.into())), "{calls:?}");
    assert!(!calls.contains(&Call::Record), "{calls:?}");
}

#[tokio::test]
async fn handoff_wait_allows_only_confirmed_continuation_into_an_empty_composer() {
    let fixture = Fixture::new();
    fixture.update(|facts| facts.state.as_mut().unwrap().handoff_pending = true);
    assert_eq!(
        fixture.wake().await,
        LiveWake::Deferred(
            Some(WakeMethod::NextCallContext),
            "handoff_delivery_pending"
        )
    );
    assert_no_delivery(&fixture.calls());
    fixture.update(|facts| {
        let state = facts.state.as_mut().unwrap();
        state.status = "awaiting_handoff".into();
        state.handoff_pending = false;
        state.handoff_attempt = Some("confirmed-attempt".into());
        facts.activity.state = ComposerState::Held {
            text: WAKE_PROMPT.into(),
            unsubmitted: true,
        };
    });
    assert_eq!(fixture.wake().await, terminal_skip("composer_unconfirmed"));
    assert_no_delivery(&fixture.calls());
    fixture.update(|facts| facts.activity.state = ComposerState::Empty);
    assert_eq!(
        fixture.wake().await,
        LiveWake::Delivered(WakeMethod::Terminal)
    );
    let calls = fixture.calls();
    assert!(
        matches!(&calls[calls.len() - 2], Call::Prompt(prompt) if prompt.starts_with("Call `get_handoff()` on `gobby-sessions`"))
    );
}

#[tokio::test]
async fn terminal_write_rechecks_authority_after_foreground_probe() {
    for (change, reason) in [
        (ForegroundChange::Active, "session_active"),
        (
            ForegroundChange::HandoffAttempt,
            "handoff_continuation_withheld",
        ),
        (ForegroundChange::OpenTurn, "composer_unconfirmed"),
    ] {
        let fixture = Fixture::new();
        fixture.update(|facts| {
            if matches!(change, ForegroundChange::HandoffAttempt) {
                let state = facts.state.as_mut().unwrap();
                state.status = "awaiting_handoff".into();
                state.handoff_attempt = Some("confirmed-attempt".into());
            }
            facts.foreground_change = Some(change);
        });
        assert_eq!(fixture.wake().await, terminal_skip(reason));
        let calls = fixture.calls();
        assert_eq!(calls.last(), Some(&Call::Foreground));
        assert_no_delivery(&calls);
    }
}

#[tokio::test]
async fn debounce_bypass_does_not_bypass_terminal_safety() {
    let fixture = Fixture::new();
    let prompt = "synthetic wake";
    fixture.update(|facts| {
        facts.state.as_mut().unwrap().debounced = true;
        facts.activity.state = ComposerState::Held {
            text: prompt.into(),
            unsubmitted: true,
        };
    });
    assert_eq!(
        fixture.dispatch(prompt, false, true).await,
        terminal_skip("composer_unconfirmed")
    );
    fixture.update(|facts| {
        facts.activity.state = ComposerState::Empty;
        facts.foreground = ForegroundProcess::BareShell;
    });
    assert_eq!(
        fixture.dispatch(WAKE_PROMPT, false, true).await,
        terminal_skip("send_keys_target_bare_shell")
    );
    fixture.update(|facts| {
        facts.foreground = ForegroundProcess::AgentCli;
        facts.change_on_lock = Some("active");
    });
    assert_eq!(
        fixture.dispatch(WAKE_PROMPT, false, true).await,
        LiveWake::Deferred(Some(WakeMethod::NextCallContext), "session_active")
    );
    fixture.update(|facts| {
        let state = facts.state.as_mut().unwrap();
        state.status = "awaiting_handoff".into();
        state.handoff_attempt = None;
    });
    assert_eq!(
        fixture.dispatch(WAKE_PROMPT, false, true).await,
        LiveWake::Deferred(None, "session_awaiting_handoff")
    );
    assert_no_delivery(&fixture.calls());
}

#[tokio::test]
async fn unknown_composer_does_not_clear_attention() {
    let fixture = Fixture::new();
    fixture.update(|facts| facts.activity.state = ComposerState::Unknown);
    assert_eq!(fixture.wake().await, terminal_skip("composer_unconfirmed"));
    let calls = fixture.calls();
    assert!(!calls.iter().any(|call| matches!(call, Call::Attention(_))));
    assert_no_delivery(&calls);
}

#[tokio::test]
async fn releasing_focus_replays_an_unread_wake_once() {
    let fixture = Fixture::new();
    fixture.update(|facts| facts.focused = true);
    assert_eq!(fixture.wake().await, terminal_skip("pane_focused"));
    assert_no_delivery(&fixture.calls());
    assert_eq!(
        fixture.release_focus().await,
        Some(LiveWake::Delivered(WakeMethod::Terminal))
    );
    assert_eq!(
        delivery_effects(&fixture.calls()),
        [&Call::Prompt(WAKE_PROMPT.into()), &Call::Record]
    );
    assert_eq!(fixture.release_focus().await, None);
}

async fn wake_expecting(fixture: &Fixture, expected: &str) -> LiveWake {
    fixture
        .dispatcher
        .dispatch(
            fixture,
            fixture,
            WakeRequest {
                session: fixture.session,
                prompt: WAKE_PROMPT,
                require_unread: true,
                bypass_debounce: false,
                expected_terminal: Some(expected),
            },
        )
        .await
        .unwrap()
}

/// G4: a focus release re-dispatches only to the terminal it withheld the wake from, and a
/// rebound route is refused before any terminal lock.
#[tokio::test]
async fn an_expected_terminal_refuses_a_rebound_route_before_the_lock() {
    let fixture = Fixture::new();
    assert_eq!(
        wake_expecting(&fixture, "withheld").await,
        terminal_skip("send_keys_target_unconfirmed")
    );
    let calls = fixture.calls();
    assert!(!calls.contains(&Call::Lock));
    assert_no_delivery(&calls);
    assert_eq!(
        wake_expecting(&fixture, "terminal").await,
        LiveWake::Delivered(WakeMethod::Terminal)
    );
}

/// G5: only the read before the lock may reconcile; both reads under the lock are read-only.
#[tokio::test]
async fn reads_under_the_terminal_lock_are_read_only() {
    let fixture = Fixture::new();
    fixture.update(|facts| facts.split_reads = true);
    assert_eq!(
        fixture.wake().await,
        LiveWake::Delivered(WakeMethod::Terminal)
    );
    let reads: Vec<Call> = fixture
        .calls()
        .into_iter()
        .filter(|call| matches!(call, Call::ReadState(_) | Call::FreshState(_)))
        .collect();
    assert_eq!(
        reads,
        [
            Call::ReadState(false),
            Call::FreshState(true),
            Call::FreshState(true)
        ]
    );
}

fn web_chat_fixture(session: Uuid) -> Fixture {
    let fixture = Fixture {
        session,
        ..Fixture::new()
    };
    fixture.update(|facts| facts.state.as_mut().unwrap().route = WakeRoute::WebChat);
    fixture
}

fn wake_request(session: Uuid) -> WakeRequest<'static> {
    WakeRequest {
        session,
        prompt: WAKE_PROMPT,
        require_unread: true,
        bypass_debounce: false,
        expected_terminal: None,
    }
}

async fn poll_once<F: std::future::Future>(
    mut future: std::pin::Pin<&mut F>,
) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test]
async fn same_session_waits_for_recording_then_reads_fresh_wake_state() {
    let fixture = web_chat_fixture(SESSION);
    let dispatcher = &fixture.dispatcher;
    let record = fixture.record_lock.lock().await;
    let mut first = std::pin::pin!(dispatcher.dispatch(&fixture, &fixture, wake_request(SESSION)));
    assert!(poll_once(first.as_mut()).await.is_pending());
    assert_eq!(fixture.calls(), vec![Call::ReadState(false), Call::WebChat]);

    let mut second = std::pin::pin!(dispatcher.dispatch(&fixture, &fixture, wake_request(SESSION)));
    assert!(poll_once(second.as_mut()).await.is_pending());
    assert!(
        fixture.calls().is_empty(),
        "same-session wake read state before the first wake recorded"
    );

    drop(record);
    assert_eq!(
        first.await.unwrap(),
        LiveWake::Delivered(WakeMethod::WebChat)
    );
    assert_eq!(
        second.await.unwrap(),
        LiveWake::Deferred(Some(WakeMethod::WebChat), "debounced")
    );
    assert_eq!(fixture.calls(), vec![Call::Record, Call::ReadState(false)]);
}

#[tokio::test]
async fn different_sessions_can_wake_while_one_is_recording() {
    let fixture = web_chat_fixture(SESSION);
    let peer = web_chat_fixture(Uuid::from_u128(2));
    let dispatcher = &fixture.dispatcher;
    let record = fixture.record_lock.lock().await;
    let mut first = std::pin::pin!(dispatcher.dispatch(&fixture, &fixture, wake_request(SESSION)));
    assert!(poll_once(first.as_mut()).await.is_pending());

    let mut second = std::pin::pin!(dispatcher.dispatch(&peer, &peer, wake_request(peer.session)));
    assert!(matches!(
        poll_once(second.as_mut()).await,
        std::task::Poll::Ready(Ok(LiveWake::Delivered(WakeMethod::WebChat)))
    ));
    assert_eq!(
        peer.calls(),
        vec![Call::ReadState(false), Call::WebChat, Call::Record]
    );
    assert_eq!(fixture.calls(), vec![Call::ReadState(false), Call::WebChat]);
    drop(record);
    assert_eq!(
        first.await.unwrap(),
        LiveWake::Delivered(WakeMethod::WebChat)
    );
}

#[tokio::test]
async fn canceling_a_wake_releases_the_session_for_the_next_caller() {
    let fixture = web_chat_fixture(SESSION);
    let dispatcher = &fixture.dispatcher;
    let record = fixture.record_lock.lock().await;
    let mut first = Box::pin(dispatcher.dispatch(&fixture, &fixture, wake_request(SESSION)));
    assert!(poll_once(first.as_mut()).await.is_pending());
    let mut second = std::pin::pin!(dispatcher.dispatch(&fixture, &fixture, wake_request(SESSION)));
    assert!(poll_once(second.as_mut()).await.is_pending());

    drop(first);
    drop(record);
    assert!(matches!(
        poll_once(second.as_mut()).await,
        std::task::Poll::Ready(Ok(LiveWake::Delivered(WakeMethod::WebChat)))
    ));
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|call| **call == Call::Record)
            .count(),
        1
    );
}
