use std::{collections::VecDeque, sync::Mutex};

use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::json;

use super::*;
use crate::sessions::{
    coordinator::{StartupKey, StartupMark},
    managed::{FinalizationFailure, ManagedRunState},
    refs::{RefResolutionError, RefUsage},
    test_support::{EXTERNAL, HUB, OTHER, PROJECT, SESSION, event, ready, row},
};

const RUN: &str = "40000000-0000-4000-8000-000000000004";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Select(Selection<'static>, EpochScope),
    IncorrectPlatformId(String),
    Effect(PreparationEffect, Option<String>, EpochScope),
    Alive(String),
    Sender(String),
    Run(String),
    Finalize,
    Mark,
    Register,
    Delete,
    Ref(String, Option<String>),
}

struct Script {
    calls: Mutex<Vec<Call>>,
    reads: Mutex<VecDeque<SelectedSession>>,
    alive: bool,
}

impl Script {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
}

impl StartupRegistration for Script {
    fn read_mark<'a>(
        &'a self,
        _key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        self.record(Call::Mark);
        Box::pin(async { Ok(None) })
    }

    fn register<'a>(
        &'a self,
        _key: StartupKey<'a>,
        _event: &'a HookEvent,
        _mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        self.record(Call::Register);
        Box::pin(async { Ok(row(HUB)) })
    }

    fn delete_mark<'a>(&'a self, _key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        self.record(Call::Delete);
        Box::pin(async { Ok(()) })
    }
}

impl PreparationOwner for Script {
    fn select<'a>(
        &'a self,
        _event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        use Selection::*;
        let step = match how {
            PlatformId(SESSION) => PlatformId(SESSION),
            PlatformId(id) => {
                self.record(Call::IncorrectPlatformId(id.into()));
                return Box::pin(async { Err(DispatchError::SeamUnavailable) });
            }
            ProjectCache(_) => ProjectCache(None),
            Mapping => Mapping,
            NativeGrokChild => NativeGrokChild,
            NamedLiveGit => NamedLiveGit,
            Exact => Exact,
            Recover => Recover,
            Compact => Compact,
            AcpParent => AcpParent,
        };
        self.record(Call::Select(step, scope));
        Box::pin(async {
            self.reads
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(DispatchError::SeamUnavailable)
        })
    }

    fn effect<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        self.record(Call::Effect(
            effect,
            session.map(|s| s.row().id.clone()),
            scope,
        ));
        Box::pin(async { Ok(None) })
    }

    fn reconcile<'a>(&'a self, _event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn tool_classes<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        Box::pin(async { Ok(ToolClassPolicy::default()) })
    }
}

impl TerminalChecks for Script {
    fn recorded_process_is_alive<'a>(&'a self, row: &'a BindingRow) -> BoxFut<'a, bool> {
        self.record(Call::Alive(row.id.clone()));
        Box::pin(async { self.alive })
    }

    fn sender_belongs_to_seat<'a>(
        &'a self,
        _event: &'a HookEvent,
        row: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        self.record(Call::Sender(row.id.clone()));
        Box::pin(async { false })
    }
}

impl ManagedRunOwner for Script {
    fn read_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ManagedRunState>, DispatchError>> {
        self.record(Call::Run(run_id.into()));
        Box::pin(async { Ok(Some(ManagedRunState::Durable)) })
    }

    fn finalize_resume<'a>(
        &'a self,
        _original_run_id: &'a str,
        _successor_run_id: &'a str,
        _child_session_id: &'a str,
    ) -> BoxFut<'a, Result<(), FinalizationFailure>> {
        self.record(Call::Finalize);
        Box::pin(async { Ok(()) })
    }
}

impl SessionRefResolver for Script {
    fn resolve<'a>(
        &'a self,
        reference: &'a str,
        project_id: Option<&'a str>,
        _usage: RefUsage,
    ) -> BoxFut<'a, Result<String, RefResolutionError>> {
        self.record(Call::Ref(reference.into(), project_id.map(str::to_owned)));
        Box::pin(async { Ok(OTHER.into()) })
    }
}

fn found(machine: &str, managed: bool) -> SelectedSession {
    SelectedSession::Candidate(SessionCandidate {
        row: row(machine),
        expected_run_id: managed.then(|| RUN.into()),
    })
}

fn nested_session_id(event: &HookEvent) -> Option<String> {
    event
        .data
        .get("tool_input")?
        .pointer("/arguments/session_id")?
        .as_str()
        .map(str::to_owned)
}

struct Case {
    name: &'static str,
    event: HookEvent,
    scope: EpochScope,
    reads: Vec<SelectedSession>,
    calls: Vec<Call>,
    alive: bool,
    early: Option<HookResponse>,
    after: Option<HookResponse>,
    bound: Option<&'static str>,
}

#[test]
fn session_preparation_orders_scoped_selection_gates_and_owner_effects() {
    use HookEventType::*;
    use PreparationEffect::*;
    use SelectedSession::Miss;
    use Selection::*;
    use SessionSource::*;

    let local = EpochScope::Local;
    let remote = EpochScope::Remote(OTHER.parse().unwrap());
    let selected = |how| Call::Select(how, local);
    let effect = |which| Call::Effect(which, Some(SESSION.into()), local);
    let remote_effect = |which| Call::Effect(which, Some(SESSION.into()), remote);
    let allow = || Some(HookResponse::default());
    let mut managed = event(AfterAgent, Codex);
    managed.data.insert(
        "terminal_context".into(),
        json!({"gobby_agent_run_id": RUN}),
    );
    let mut originator = event(BeforeTool, Codex);
    originator.project_id = Some("project-test".into());
    originator
        .data
        .insert("tool_name".into(), json!("mcp__gobby__call_tool"));
    originator
        .data
        .insert("tool_input".into(), json!({"session_id": OTHER}));
    let mut task_tool = event(BeforeTool, Codex);
    task_tool
        .metadata
        .insert("_native_hook_type".into(), json!("PreToolUse"));
    task_tool
        .data
        .insert("tool_name".into(), json!("mcp__gobby__call_tool"));
    task_tool.data.insert(
        "tool_input".into(),
        json!({"arguments": {"session_id": "#7"}}),
    );
    let mut acp = event(BeforeAgent, Claude);
    acp.data
        .insert("terminal_context".into(), json!({"gobby_acp_child": "1"}));
    let mut start = event(SessionStart, Codex);
    start
        .metadata
        .insert("_platform_session_id".into(), json!(SESSION));
    let compact_refusal = json!({
        "error": "Compact continuation matches multiple persisted sessions.",
        "error_code": "compact_identity_ambiguous",
        "conflicting_session_ids": [SESSION, OTHER],
    });
    let cases = [
        Case {
            name: "native child before terminal proof and writes",
            event: event(Stop, Grok),
            scope: local,
            reads: vec![Miss, Miss, found(HUB, true)],
            calls: vec![
                selected(ProjectCache(None)),
                selected(Mapping),
                selected(NativeGrokChild),
                effect(EnrichTaskContext),
            ],
            alive: true,
            early: allow(),
            after: None,
            bound: Some(SESSION),
        },
        Case {
            name: "live CLI before managed gate",
            event: event(SessionEnd, Codex),
            scope: local,
            reads: vec![Miss, found(HUB, true)],
            calls: vec![
                selected(ProjectCache(None)),
                selected(Mapping),
                effect(EnrichTaskContext),
                Call::Alive(SESSION.into()),
                Call::Sender(SESSION.into()),
            ],
            alive: true,
            early: allow(),
            after: None,
            bound: Some(SESSION),
        },
        Case {
            name: "ambiguous managed delivery never mutates",
            event: event(Stop, Codex),
            scope: local,
            reads: vec![found(HUB, true)],
            calls: vec![selected(ProjectCache(None)), effect(EnrichTaskContext)],
            alive: false,
            early: allow(),
            after: None,
            bound: Some(SESSION),
        },
        Case {
            name: "cache recheck then exact, gate, writes, activation boundary and observers",
            event: managed,
            scope: local,
            reads: vec![Miss, Miss, Miss, found(HUB, true), found(HUB, true)],
            calls: vec![
                selected(ProjectCache(None)),
                selected(Mapping),
                selected(Mapping),
                selected(Exact),
                effect(EnrichTaskContext),
                Call::Run(RUN.into()),
                effect(BackfillTerminal),
                effect(ReviveExpired),
                effect(RepairCodexSeat),
                effect(SettleReceipts),
                selected(PlatformId(SESSION)),
                effect(ActivityPulse),
                effect(MachineIngress),
                effect(RecheckTranscript),
            ],
            alive: false,
            early: None,
            after: None,
            bound: Some(SESSION),
        },
        Case {
            name: "foreign originator blocks after remote activity and before recheck",
            event: originator,
            scope: remote,
            reads: vec![found(OTHER, false), found(OTHER, false)],
            calls: vec![
                Call::Select(ProjectCache(None), remote),
                remote_effect(BackfillTerminal),
                remote_effect(ReviveExpired),
                remote_effect(EnrichTaskContext),
                remote_effect(SettleReceipts),
                Call::Select(PlatformId(SESSION), remote),
                remote_effect(ActivityPulse),
                remote_effect(MachineIngress),
                Call::Ref(OTHER.into(), Some("project-test".into())),
            ],
            alive: true,
            early: None,
            after: Some(HookResponse {
                decision: HookDecision::Block,
                reason: Some(format!(
                    "session_id '{OTHER}' does not name this session ({SESSION}). A session may originate Gobby MCP calls only as itself: pass your own session_id or omit it, and name another session only inside arguments."
                )),
                ..Default::default()
            }),
            bound: Some(SESSION),
        },
        Case {
            name: "nested tool target resolves before transcript and native binding checks",
            event: task_tool,
            scope: local,
            reads: vec![found(HUB, false), found(HUB, false)],
            calls: vec![
                selected(ProjectCache(None)),
                effect(BackfillTerminal),
                effect(ReviveExpired),
                effect(RepairCodexSeat),
                effect(EnrichTaskContext),
                effect(SettleReceipts),
                selected(PlatformId(SESSION)),
                effect(ActivityPulse),
                effect(MachineIngress),
                Call::Ref("#7".into(), None),
                effect(RecheckTranscript),
                effect(ReconcileNativeBindings),
            ],
            alive: false,
            early: None,
            after: None,
            bound: Some(SESSION),
        },
        Case {
            name: "start validates explicit row without generic lookup or early activity",
            event: start,
            scope: local,
            reads: vec![found(HUB, false), found(HUB, false)],
            calls: vec![
                selected(PlatformId(SESSION)),
                selected(PlatformId(SESSION)),
                effect(MachineIngress),
                effect(RecheckTranscript),
            ],
            alive: false,
            early: None,
            after: None,
            bound: Some(SESSION),
        },
        Case {
            name: "compact refusal stops before startup mark and registration",
            event: event(BeforeAgent, Codex),
            scope: local,
            reads: vec![
                Miss,
                Miss,
                Miss,
                Miss,
                Miss,
                SelectedSession::CompactRefusal(compact_refusal),
            ],
            calls: vec![
                selected(ProjectCache(None)),
                selected(Mapping),
                selected(Mapping),
                selected(Exact),
                selected(Recover),
                selected(Compact),
                Call::Effect(MachineIngress, None, local),
            ],
            alive: false,
            early: None,
            after: None,
            bound: None,
        },
        Case {
            name: "git lookup never mints a row",
            event: event(BeforeTool, Git),
            scope: local,
            reads: vec![Miss, Miss, Miss],
            calls: vec![
                selected(ProjectCache(None)),
                selected(Mapping),
                selected(NamedLiveGit),
                Call::Effect(MachineIngress, None, local),
            ],
            alive: false,
            early: None,
            after: None,
            bound: None,
        },
        Case {
            name: "orphan notification never materializes",
            event: event(Notification, Codex),
            scope: local,
            reads: vec![Miss, Miss, Miss, Miss, Miss, Miss],
            calls: vec![
                selected(ProjectCache(None)),
                selected(Mapping),
                selected(Mapping),
                selected(Exact),
                selected(Recover),
                selected(Compact),
                Call::Effect(MachineIngress, None, local),
            ],
            alive: false,
            early: None,
            after: None,
            bound: None,
        },
        Case {
            name: "ACP child without a web chat parent cannot register",
            event: acp,
            scope: local,
            reads: vec![Miss, Miss, Miss, Miss, Miss, Miss, Miss],
            calls: vec![
                selected(ProjectCache(None)),
                selected(Mapping),
                selected(Mapping),
                selected(Exact),
                selected(Recover),
                selected(Compact),
                selected(AcpParent),
                Call::Effect(MachineIngress, None, local),
            ],
            alive: false,
            early: None,
            after: None,
            bound: None,
        },
        Case {
            name: "startup mark registration runs after exhausting read candidates",
            event: event(BeforeAgent, Codex),
            scope: local,
            reads: vec![Miss, Miss, Miss, Miss, Miss, Miss, found(HUB, false)],
            calls: vec![
                selected(ProjectCache(None)),
                selected(Mapping),
                selected(Mapping),
                selected(Exact),
                selected(Recover),
                selected(Compact),
                Call::Mark,
                Call::Register,
                effect(BackfillTerminal),
                effect(ReviveExpired),
                effect(RepairCodexSeat),
                effect(EnrichTaskContext),
                effect(SettleReceipts),
                selected(PlatformId(SESSION)),
                effect(ActivityPulse),
                effect(MachineIngress),
                effect(RecheckTranscript),
            ],
            alive: false,
            early: None,
            after: None,
            bound: Some(SESSION),
        },
    ];
    let (actual, expected): (Vec<_>, Vec<_>) = cases
        .into_iter()
        .map(|case| {
            let Case {
                name,
                mut event,
                scope,
                reads,
                calls,
                alive,
                early,
                after,
                bound,
            } = case;
            let expected_nested_session = match nested_session_id(&event).as_deref() {
                Some("#7") => Some(OTHER.into()),
                other => other.map(str::to_owned),
            };
            let expected_resolution_error = reads.iter().find_map(|read| match read {
                SelectedSession::CompactRefusal(detail) => Some(detail.clone()),
                _ => None,
            });
            let script = Script {
                calls: Mutex::default(),
                reads: Mutex::new(reads.into()),
                alive,
            };
            let coordinator = SessionCoordinator::default();
            let preparation: &dyn SessionPreparation = &CoordinatedPreparation {
                coordinator: &coordinator,
                hub_machine: HUB,
                owner: &script,
                terminal: &script,
                managed: &script,
                refs: Some(&script),
            };
            let prepared =
                ready(preparation.prepare(&mut event, scope, None, Instant::now(), &mut None));
            let post = if matches!(prepared, Ok(None)) {
                Some(ready(
                    preparation.post_activation(&mut event, scope, &mut None),
                ))
            } else {
                None
            };
            let owner_id = event
                .metadata
                .get("_platform_session_id")
                .and_then(serde_json::Value::as_str);
            let expected_post = early.is_none().then_some(Ok(after));
            (
                (
                    name,
                    prepared,
                    post,
                    owner_id.map(str::to_owned),
                    event.metadata.get("_session_resolution_error").cloned(),
                    nested_session_id(&event),
                    script.calls.into_inner().unwrap(),
                    script.reads.into_inner().unwrap().len(),
                ),
                (
                    name,
                    Ok(early),
                    expected_post,
                    bound.map(str::to_owned),
                    expected_resolution_error,
                    expected_nested_session,
                    calls,
                    0,
                ),
            )
        })
        .unzip();
    assert_eq!(actual, expected);
}

#[test]
fn inherited_grok_hint_with_native_process_proof_wins_before_mapping() {
    let script = Script {
        calls: Mutex::default(),
        reads: Mutex::new([SelectedSession::Miss, found(HUB, false)].into()),
        alive: false,
    };
    let coordinator = SessionCoordinator::default();
    let preparation = CoordinatedPreparation {
        coordinator: &coordinator,
        hub_machine: HUB,
        owner: &script,
        terminal: &script,
        managed: &script,
        refs: None,
    };
    let mut event = event(HookEventType::Stop, SessionSource::Grok);
    event
        .metadata
        .insert("_platform_session_id".into(), json!(SESSION));
    let result = ready(preparation.prepare(
        &mut event,
        EpochScope::Local,
        None,
        Instant::now(),
        &mut None,
    ));

    assert_eq!(
        script.calls.into_inner().unwrap(),
        [
            Call::Select(Selection::PlatformId(SESSION), EpochScope::Local),
            Call::Select(Selection::NativeGrokChild, EpochScope::Local),
            Call::Effect(
                PreparationEffect::EnrichTaskContext,
                Some(SESSION.into()),
                EpochScope::Local
            ),
        ],
    );
    assert_eq!(result, Ok(Some(HookResponse::default())));
    assert_eq!(
        event.metadata.get("_native_subagent_binding"),
        Some(&json!(true))
    );
}

#[test]
fn inherited_grok_hint_without_native_owner_falls_through_to_mapping() {
    let script = Script {
        calls: Mutex::default(),
        reads: Mutex::new(
            [
                SelectedSession::Miss,
                SelectedSession::Miss,
                SelectedSession::Miss,
                found(HUB, false),
            ]
            .into(),
        ),
        alive: false,
    };
    let coordinator = SessionCoordinator::default();
    let preparation = CoordinatedPreparation {
        coordinator: &coordinator,
        hub_machine: HUB,
        owner: &script,
        terminal: &script,
        managed: &script,
        refs: None,
    };
    let mut event = event(HookEventType::Stop, SessionSource::Grok);
    event
        .metadata
        .insert("_platform_session_id".into(), json!(SESSION));
    let result = ready(preparation.prepare(
        &mut event,
        EpochScope::Local,
        None,
        Instant::now(),
        &mut None,
    ));

    assert!(script.calls.into_inner().unwrap().starts_with(&[
        Call::Select(Selection::PlatformId(SESSION), EpochScope::Local),
        Call::Select(Selection::NativeGrokChild, EpochScope::Local),
        Call::Select(Selection::ProjectCache(None), EpochScope::Local),
        Call::Select(Selection::Mapping, EpochScope::Local),
    ]));
    assert_eq!(result, Ok(None));
    assert!(!event.metadata.contains_key("_native_subagent_binding"));
}

#[test]
fn transcript_recheck_budget_resets_only_for_verified_local_lifecycle_events() {
    use HookEventType::{SessionEnd, SessionStart};

    let session = Uuid::parse_str(SESSION).unwrap();
    for (kind, machine, reset) in [
        (SessionStart, HUB, true),
        (SessionEnd, HUB, true),
        (SessionStart, OTHER, false),
        (SessionEnd, OTHER, false),
    ] {
        let script = Script {
            calls: Mutex::default(),
            reads: Mutex::new(VecDeque::from([found(machine, false)])),
            alive: false,
        };
        let coordinator = SessionCoordinator::default();
        let preparation = CoordinatedPreparation {
            coordinator: &coordinator,
            hub_machine: HUB,
            owner: &script,
            terminal: &script,
            managed: &script,
            refs: None,
        };
        for _ in 0..8 {
            assert!(coordinator.reserve_transcript_recheck(session));
        }
        assert!(!coordinator.reserve_transcript_recheck(session));

        let mut event = event(kind, SessionSource::Codex);
        event
            .metadata
            .insert("_platform_session_id".into(), json!(SESSION));
        if kind == SessionStart {
            ready(preparation.reconcile(&mut event, EpochScope::Local, &mut None)).unwrap();
        } else {
            assert_eq!(
                ready(preparation.post_activation(&mut event, EpochScope::Local, &mut None)),
                Ok(None)
            );
        }
        assert_eq!(
            coordinator.reserve_transcript_recheck(session),
            reset,
            "{kind:?} at {machine}"
        );
        assert!(script.reads.into_inner().unwrap().is_empty());
        assert!(
            !script
                .calls
                .into_inner()
                .unwrap()
                .iter()
                .any(|call| matches!(call, Call::Effect(PreparationEffect::RecheckTranscript, ..)))
        );
    }
}

#[test]
fn preparation_hands_back_the_verified_session_binding() {
    let script = Script {
        calls: Mutex::default(),
        reads: Mutex::new([found(OTHER, false), found(OTHER, false)].into()),
        alive: false,
    };
    let coordinator = SessionCoordinator::default();
    let preparation = CoordinatedPreparation {
        coordinator: &coordinator,
        hub_machine: HUB,
        owner: &script,
        terminal: &script,
        managed: &script,
        refs: None,
    };
    let scope = EpochScope::Remote(OTHER.parse().unwrap());
    let mut event = event(HookEventType::Stop, SessionSource::Codex);
    event
        .metadata
        .insert("_platform_session_id".into(), json!(SESSION));
    let forged = json!({
        "session_id": SESSION,
        "machine_id": HUB,
        "project_id": HUB,
        "source": "claude",
        "external_id": "forged",
    });
    event
        .metadata
        .insert("session_binding".into(), forged.clone());
    event.data.insert("session_binding".into(), forged);
    let (mut prepared, mut activated) = (None, None);
    assert_eq!(
        ready(preparation.prepare(&mut event, scope, None, Instant::now(), &mut prepared)),
        Ok(None)
    );
    assert_eq!(
        ready(preparation.post_activation(&mut event, scope, &mut activated)),
        Ok(None)
    );
    let verified = Some(SessionBinding {
        session_id: SESSION.parse().unwrap(),
        machine_id: OTHER.parse().unwrap(),
        project_id: PROJECT.parse().unwrap(),
        source: "codex".into(),
        external_id: EXTERNAL.into(),
    });
    assert_eq!((prepared, activated), (verified.clone(), verified));
}

// A start's reconcile hands back the settled row only when it verifies for the delivery's own
// machine and provider session. A non-local start's event is left as it was.
#[test]
fn start_reconcile_binds_only_the_verified_settled_row() {
    let remote = EpochScope::Remote(OTHER.parse().unwrap());
    let verified = |machine: &str| SessionBinding {
        session_id: SESSION.parse().unwrap(),
        machine_id: machine.parse().unwrap(),
        project_id: PROJECT.parse().unwrap(),
        source: "codex".into(),
        external_id: EXTERNAL.into(),
    };
    for (scope, machine, external, expected) in [
        (EpochScope::Local, HUB, EXTERNAL, Some(verified(HUB))),
        (EpochScope::Local, HUB, "another-thread", None),
        (EpochScope::Local, OTHER, EXTERNAL, None),
        (remote, OTHER, EXTERNAL, Some(verified(OTHER))),
        (remote, OTHER, "another-thread", None),
    ] {
        let script = Script {
            calls: Mutex::default(),
            reads: Mutex::new([found(machine, false)].into()),
            alive: false,
        };
        let coordinator = SessionCoordinator::default();
        let preparation = CoordinatedPreparation {
            coordinator: &coordinator,
            hub_machine: HUB,
            owner: &script,
            terminal: &script,
            managed: &script,
            refs: None,
        };
        let mut event = event(HookEventType::SessionStart, SessionSource::Codex);
        event.session_id = external.into();
        event
            .metadata
            .insert("_platform_session_id".into(), json!(SESSION));
        let before = event.metadata.clone();
        let mut binding = None;
        ready(preparation.reconcile(&mut event, scope, &mut binding)).unwrap();
        assert_eq!(binding, expected, "{scope:?} {machine} {external}");
        if scope != EpochScope::Local {
            assert_eq!(event.metadata, before);
        }
    }
}

#[test]
fn preparation_keeps_an_inbound_platform_session_id_only_for_an_owned_hub_row() {
    // The deferred activation trusts this key after preparation, so preparation must
    // drop an inbound value the hub does not prove this machine owns.
    let cases = [
        ("hub has no such row", SelectedSession::Miss, None),
        ("row owned by another machine", found(OTHER, false), None),
        ("owned hub row", found(HUB, false), Some(SESSION)),
    ];
    for (name, read, kept) in cases {
        let script = Script {
            calls: Mutex::default(),
            reads: Mutex::new(VecDeque::from([read])),
            alive: false,
        };
        let coordinator = SessionCoordinator::default();
        let preparation = CoordinatedPreparation {
            coordinator: &coordinator,
            hub_machine: HUB,
            owner: &script,
            terminal: &script,
            managed: &script,
            refs: None,
        };
        let mut event = event(HookEventType::BeforeAgent, SessionSource::Claude);
        event.session_id.clear();
        event
            .metadata
            .insert("_platform_session_id".into(), json!(SESSION));
        event
            .metadata
            .insert("_platform_session_machine".into(), json!(OTHER));

        let prepared = ready(preparation.prepare(
            &mut event,
            EpochScope::Local,
            None,
            Instant::now(),
            &mut None,
        ));

        assert_eq!(prepared, Ok(None), "{name}");
        let binding = |key| event.metadata.get(key).and_then(serde_json::Value::as_str);
        assert_eq!(binding("_platform_session_id"), kept, "{name}");
        assert_eq!(
            binding("_platform_session_machine"),
            kept.map(|_| HUB),
            "{name}: the admitted machine rides only with the kept id"
        );
        assert!(script.reads.into_inner().unwrap().is_empty(), "{name}");
    }
}

/// Prepare `event` against one owned hub candidate with an inbound
/// `_session_just_materialized` marker. Activation skips the deferred check for a marked
/// delivery, so only a registration this preparation verified may carry the marker: a
/// delivery bound to an existing row must lose it.
fn assert_inbound_marker_dropped(mut event: HookEvent) {
    let script = Script {
        calls: Mutex::default(),
        reads: Mutex::new(VecDeque::from([found(HUB, false)])),
        alive: false,
    };
    let coordinator = SessionCoordinator::default();
    let preparation = CoordinatedPreparation {
        coordinator: &coordinator,
        hub_machine: HUB,
        owner: &script,
        terminal: &script,
        managed: &script,
        refs: None,
    };
    event
        .metadata
        .insert("_session_just_materialized".into(), json!(true));

    let prepared = ready(preparation.prepare(
        &mut event,
        EpochScope::Local,
        None,
        Instant::now(),
        &mut None,
    ));

    assert!(prepared.is_ok(), "{prepared:?}");
    assert_eq!(
        event.metadata.get("_platform_session_id"),
        Some(&json!(SESSION)),
        "the existing row is bound"
    );
    assert_eq!(
        event.metadata.get("_session_just_materialized"),
        None,
        "the inbound marker does not survive preparation"
    );
    assert!(script.reads.into_inner().unwrap().is_empty());
}

#[test]
fn preparation_drops_an_inbound_just_materialized_marker_from_an_explicit_binding() {
    let mut event = event(HookEventType::BeforeAgent, SessionSource::Claude);
    event.session_id.clear();
    event
        .metadata
        .insert("_platform_session_id".into(), json!(SESSION));
    assert_inbound_marker_dropped(event);
}

#[test]
fn preparation_drops_an_inbound_just_materialized_marker_from_a_resolved_existing_binding() {
    assert_inbound_marker_dropped(event(HookEventType::BeforeAgent, SessionSource::Claude));
}
