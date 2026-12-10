#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;
#[path = "support/observer_reads.rs"]
pub mod observer_reads;

use std::sync::Arc;

use gobby_workflows::definitions::RuleTriggerEvent;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::event::{HookDecision, HookEventType};
use lifecycle_fixtures::{
    NoteGate, ObservationKind as Kind, ObserverResult, ScriptedObservers, ScriptedPass, hook, note,
    run_case, subject,
};
use serde_json::{Map, json};

#[tokio::test]
async fn aggregate_benign_denials_are_ordered() {
    let lifecycle = subject(Arc::new(ScriptedObservers::default()));
    let mut pass = ScriptedPass {
        gates: vec![
            NoteGate {
                name: "fixture-first".into(),
                reason: "First observation declined".into(),
            },
            NoteGate {
                name: "fixture-second".into(),
                reason: "Second observation declined".into(),
            },
        ],
        ..Default::default()
    };
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::Stop),
        &Map::new(),
        &mut pass,
    )
    .await
    .expect("completed fixture observation");
    assert_eq!(result.response.decision, HookDecision::Block);
    assert_eq!(
        result.response.reason.as_deref(),
        Some(
            "Rule enforced by Gobby: [aggregated:2-gates]\n1. [fixture-first] First observation declined\n2. [fixture-second] Second observation declined"
        )
    );
    assert_eq!(pass.reads.len(), 1);
    assert_eq!(
        pass.reads[0].triggers,
        vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::Stop]
    );
}

#[tokio::test]
async fn repeat_observation_keeps_response_feedback() {
    let observers = Arc::new(ScriptedObservers::new([(
        Kind::Plan,
        note("fixture_note", json!("observed note")),
    )]));
    let lifecycle = subject(observers.clone());
    let mut pass = ScriptedPass {
        feedback_key: Some("fixture_note".into()),
        ..Default::default()
    };
    pass.response
        .add_context([("fixture-base".into(), "initial feedback".into())], false);
    let event = hook(HookEventType::BeforeAgent);
    for _ in 0..2 {
        let result = run_case(&lifecycle, &event, &Map::new(), &mut pass)
            .await
            .expect("completed fixture observation");
        assert_eq!(
            result.response.context_parts,
            vec![
                ("fixture-base".to_owned(), "initial feedback".to_owned()),
                ("fixture-observation".to_owned(), "observed note".to_owned())
            ]
        );
    }
    assert_eq!(pass.reads.len(), 2);
    assert_eq!(
        observers
            .reads()
            .iter()
            .filter(|read| read.kind == Kind::Plan)
            .count(),
        2
    );
}

#[tokio::test]
async fn recovery_updates_only_its_observation_scope() {
    let observers = Arc::new(ScriptedObservers::new([(
        Kind::Context,
        note("fixture_observation", json!("new")),
    )]));
    let lifecycle = subject(observers);
    let snapshot = Map::from_iter([
        ("fixture_observation".into(), json!("old")),
        ("fixture_sibling".into(), json!("unchanged")),
    ]);
    let mut pass = ScriptedPass::default();
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &snapshot,
        &mut pass,
    )
    .await
    .expect("completed fixture observation");
    assert_eq!(
        result.eager_changes,
        Map::from_iter([("fixture_observation".into(), json!("new"))])
    );
    assert_eq!(
        pass.reads[0].variables.get("fixture_sibling"),
        Some(&json!("unchanged"))
    );
    assert_eq!(snapshot.get("fixture_observation"), Some(&json!("old")));
    assert_eq!(snapshot.get("fixture_sibling"), Some(&json!("unchanged")));
}

#[tokio::test]
async fn after_tool_observation_keeps_event_kind_distinct() {
    let observers = Arc::new(ScriptedObservers::default());
    let lifecycle = subject(observers.clone());
    let mut pass = ScriptedPass::default();
    for kind in [HookEventType::BeforeTool, HookEventType::AfterTool] {
        assert!(
            run_case(&lifecycle, &hook(kind), &Map::new(), &mut pass)
                .await
                .is_ok()
        );
    }
    let reads: Vec<_> = observers
        .reads()
        .into_iter()
        .map(|read| (read.event, read.kind))
        .collect();
    assert_eq!(
        reads,
        vec![
            (HookEventType::BeforeTool, Kind::Interrupt),
            (HookEventType::BeforeTool, Kind::Plan),
            (HookEventType::AfterTool, Kind::Interrupt),
            (HookEventType::AfterTool, Kind::Plan),
            (HookEventType::AfterTool, Kind::Commit),
            (HookEventType::AfterTool, Kind::Mcp),
            (HookEventType::AfterTool, Kind::Context),
        ]
    );
    assert_eq!(pass.reads[0].triggers, vec![RuleTriggerEvent::BeforeTool]);
    assert_eq!(pass.reads[1].triggers, vec![RuleTriggerEvent::AfterTool]);
}

#[tokio::test]
async fn observers_keep_declared_order_and_deltas() {
    let observers = Arc::new(ScriptedObservers::new([
        (Kind::Interrupt, note("fixture_interrupt", json!("first"))),
        (Kind::Terminal, note("fixture_terminal", json!("terminal"))),
        (Kind::Plan, ObserverResult::Failed),
        (Kind::Commit, note("fixture_commit", json!("commit note"))),
        (Kind::Mcp, note("fixture_mcp", json!("ordinary metadata"))),
        (Kind::Context, note("fixture_context", json!("last"))),
    ]));
    let lifecycle = subject(observers.clone());
    let snapshot = Map::from_iter([("fixture_plan".into(), json!("prior note"))]);
    let mut pass = ScriptedPass::default();
    let first = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &snapshot,
        &mut pass,
    )
    .await
    .expect("ordinary failure continues");
    let second = run_case(
        &lifecycle,
        &hook(HookEventType::AfterTool),
        &snapshot,
        &mut pass,
    )
    .await
    .expect("ordinary failure continues");
    let reads = observers.reads();
    let order: Vec<_> = reads.iter().map(|read| read.kind).collect();
    assert_eq!(
        order,
        vec![
            Kind::Interrupt,
            Kind::Terminal,
            Kind::Plan,
            Kind::Context,
            Kind::Interrupt,
            Kind::Plan,
            Kind::Commit,
            Kind::Mcp,
            Kind::Context
        ]
    );
    assert_eq!(
        reads[1].variables.get("fixture_interrupt"),
        Some(&json!("first"))
    );
    assert_eq!(
        reads[3].variables.get("fixture_terminal"),
        Some(&json!("terminal"))
    );
    assert_eq!(
        reads[7].variables.get("fixture_commit"),
        Some(&json!("commit note"))
    );
    assert_eq!(
        pass.reads[0].variables.get("fixture_plan"),
        Some(&json!("prior note"))
    );
    assert_eq!(
        pass.reads[1].variables.get("fixture_mcp"),
        Some(&json!("ordinary metadata"))
    );
    assert_eq!(first.response.decision, HookDecision::Allow);
    assert_eq!(second.response.decision, HookDecision::Allow);
    assert_eq!(
        first.eager_changes,
        Map::from_iter([
            ("fixture_interrupt".into(), json!("first")),
            ("fixture_terminal".into(), json!("terminal")),
            ("fixture_context".into(), json!("last"))
        ])
    );
    assert_eq!(
        second.eager_changes,
        Map::from_iter([
            ("fixture_interrupt".into(), json!("first")),
            ("fixture_commit".into(), json!("commit note")),
            ("fixture_mcp".into(), json!("ordinary metadata")),
            ("fixture_context".into(), json!("last"))
        ])
    );
}

#[tokio::test]
async fn observer_deadline_aborts_before_pass() {
    let slow = Arc::new(ScriptedObservers::new([(
        Kind::Plan,
        ObserverResult::Deadline,
    )]));
    let lifecycle = subject(slow.clone());
    let mut pass = ScriptedPass::default();
    let snapshot = Map::new();
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &snapshot,
        &mut pass,
    )
    .await;
    assert!(matches!(result, Err(DriverError::DeadlineExceeded)));
    assert!(pass.reads.is_empty());
    assert_eq!(
        slow.reads()
            .iter()
            .map(|read| read.kind)
            .collect::<Vec<_>>(),
        vec![Kind::Interrupt, Kind::Terminal, Kind::Plan]
    );
}

#[tokio::test]
async fn complete_observer_value_is_not_compacted_for_logic() {
    let complete = format!(
        "{}final ordinary note",
        "passive observation text ".repeat(2048)
    );
    let observers = Arc::new(ScriptedObservers::new([(
        Kind::Context,
        note("fixture_complete", json!(complete)),
    )]));
    let lifecycle = subject(observers);
    let mut pass = ScriptedPass::default();
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &Map::new(),
        &mut pass,
    )
    .await
    .expect("completed fixture observation");
    assert_eq!(
        pass.reads[0].variables.get("fixture_complete"),
        Some(&json!(complete))
    );
    assert_eq!(
        result.eager_changes.get("fixture_complete"),
        Some(&json!(complete))
    );
    assert_eq!(result.response.decision, HookDecision::Allow);
}

// Red 9b. The recheck gate is core.py:707-721: before-tool, no block gates, a non-empty
// deferred proxy-hook list, then a declarative rewrite or a proxy change. The recheck
// (core.py:746-752) omits base_merge_write (ruling 16); the replay is block-effects-only and
// the response keeps the first pass's outputs plus the replay's gates (core.py:784-805).
#[tokio::test]
async fn rewritten_command_must_pass_enforcement_again() {
    use driver_cases::PassMode;
    use lifecycle_rewrite::subject as rewrite_subject;
    use lifecycle_rewrite::{
        ENFORCEMENT_REASON, EnforcementCall as Call, PassCall, ProxyCall, ProxyResult,
        RecordingEnforcement, ScriptedPasses, ScriptedProxy, Seams, gate, object, pass, proxy_hook,
        replay, run_before_tool,
    };

    let edit = json!({"file_path": "fixture/notes.txt", "old_string": "a", "new_string": "b"});
    let edited =
        json!({"file_path": "fixture/notes.txt", "old_string": "a", "new_string": "rewritten"});

    // Ruling 16: the admission lets the original Edit through; the recheck of the rewritten
    // input runs without it and denies.
    let enforcement = Arc::new(RecordingEnforcement::default());
    let proxy = Arc::new(ScriptedProxy::new(ProxyResult::Unchanged));
    let lifecycle = rewrite_subject(Seams {
        enforcement: enforcement.clone(),
        proxies: proxy.clone(),
        ..Seams::default()
    });
    let mut passes = ScriptedPasses::new([pass(
        Some(object(edited.clone())),
        vec![proxy_hook()],
        Vec::new(),
    )]);
    let result = run_before_tool(
        &lifecycle,
        json!({"tool_name": "Edit", "tool_input": edit}),
        true,
        &mut passes,
    )
    .await
    .expect("completed fixture rewrite");
    assert_eq!(result.response.decision, HookDecision::Block);
    assert_eq!(result.response.reason.as_deref(), Some(ENFORCEMENT_REASON));
    assert_eq!(
        enforcement.calls(),
        vec![
            Call::Agent {
                tool_input: edit.clone(),
                base_merge_write: true
            },
            Call::Step {
                tool_input: edit.clone()
            },
            Call::Agent {
                tool_input: edited.clone(),
                base_merge_write: false
            },
        ]
    );
    assert_eq!(
        proxy.calls(),
        vec![ProxyCall {
            hooks: vec!["fixture-proxy".into()],
            tool_input: edited.clone()
        }]
    );
    assert_eq!(
        passes.calls,
        vec![PassCall {
            mode: PassMode::Full,
            tool_input: edit.clone()
        }]
    );

    // An original-input denial prevents proxy execution.
    let command = json!({"command": "fixture-original", "description": "fixture"});
    let enforcement = Arc::new(RecordingEnforcement::default());
    let proxy = Arc::new(ScriptedProxy::new(ProxyResult::Unchanged));
    let lifecycle = rewrite_subject(Seams {
        enforcement: enforcement.clone(),
        proxies: proxy.clone(),
        ..Seams::default()
    });
    let mut passes = ScriptedPasses::new([pass(
        None,
        vec![proxy_hook()],
        vec![gate("fixture-original-gate", "Original input declined")],
    )]);
    let result = run_before_tool(
        &lifecycle,
        json!({"tool_name": "Bash", "tool_input": command}),
        false,
        &mut passes,
    )
    .await
    .expect("completed fixture denial");
    assert_eq!(result.response.decision, HookDecision::Block);
    assert_eq!(
        result.response.reason.as_deref(),
        Some("Rule enforced by Gobby: [fixture-original-gate]\nOriginal input declined")
    );
    assert_eq!(proxy.calls(), Vec::new());
    assert_eq!(
        enforcement.calls(),
        vec![
            Call::Agent {
                tool_input: command.clone(),
                base_merge_write: false
            },
            Call::Step {
                tool_input: command.clone()
            },
        ]
    );

    // A transformed-input denial prevents forwarding; the replay sees the proxied input.
    let rewritten = json!({"command": "fixture-rewritten", "description": "fixture"});
    let proxied = json!({"command": "fixture-proxied", "description": "fixture"});
    for replay_gates in [
        vec![gate("fixture-replay-gate", "Transformed input declined")],
        Vec::new(),
    ] {
        let denied = !replay_gates.is_empty();
        let enforcement = Arc::new(RecordingEnforcement::default());
        let proxy = Arc::new(ScriptedProxy::new(ProxyResult::Changed(object(
            proxied.clone(),
        ))));
        let lifecycle = rewrite_subject(Seams {
            enforcement: enforcement.clone(),
            proxies: proxy.clone(),
            ..Seams::default()
        });
        let mut passes = ScriptedPasses::new([
            pass(
                Some(object(rewritten.clone())),
                vec![proxy_hook()],
                Vec::new(),
            ),
            replay(replay_gates),
        ]);
        let result = run_before_tool(
            &lifecycle,
            json!({"tool_name": "Bash", "tool_input": command}),
            false,
            &mut passes,
        )
        .await
        .expect("completed fixture replay");
        if denied {
            assert_eq!(result.response.decision, HookDecision::Block);
            assert_eq!(
                result.response.reason.as_deref(),
                Some("Rule enforced by Gobby: [fixture-replay-gate]\nTransformed input declined")
            );
        } else {
            // Allow keeps the exact replacement input (evaluation.py:188-207).
            assert_eq!(result.response.decision, HookDecision::Allow);
            assert_eq!(
                result.response.modified_input,
                Some(object(proxied.clone()))
            );
        }
        assert_eq!(
            result.response.context_parts,
            vec![("fixture-pass".to_owned(), "first pass note".to_owned())]
        );
        assert_eq!(
            passes.calls,
            vec![
                PassCall {
                    mode: PassMode::Full,
                    tool_input: command.clone()
                },
                PassCall {
                    mode: PassMode::BlockEffectsOnly,
                    tool_input: proxied.clone()
                },
            ]
        );
        // The recheck causes no duplicate external effect.
        assert_eq!(
            proxy.calls(),
            vec![ProxyCall {
                hooks: vec!["fixture-proxy".into()],
                tool_input: rewritten.clone()
            }]
        );
        assert_eq!(
            enforcement.calls(),
            vec![
                Call::Agent {
                    tool_input: command.clone(),
                    base_merge_write: false
                },
                Call::Step {
                    tool_input: command.clone()
                },
                Call::Agent {
                    tool_input: proxied.clone(),
                    base_merge_write: false
                },
                Call::Step {
                    tool_input: proxied.clone()
                },
            ]
        );
    }

    // Control: no rewrite and an unchanged proxy result is admitted with no recheck.
    let enforcement = Arc::new(RecordingEnforcement::default());
    let proxy = Arc::new(ScriptedProxy::new(ProxyResult::Unchanged));
    let lifecycle = rewrite_subject(Seams {
        enforcement: enforcement.clone(),
        proxies: proxy.clone(),
        ..Seams::default()
    });
    let mut passes = ScriptedPasses::new([pass(None, vec![proxy_hook()], Vec::new())]);
    let result = run_before_tool(
        &lifecycle,
        json!({"tool_name": "Edit", "tool_input": edit}),
        true,
        &mut passes,
    )
    .await
    .expect("completed fixture control");
    assert_eq!(result.response.decision, HookDecision::Allow);
    assert_eq!(
        enforcement.calls(),
        vec![
            Call::Agent {
                tool_input: edit.clone(),
                base_merge_write: true
            },
            Call::Step {
                tool_input: edit.clone()
            },
        ]
    );
    assert_eq!(passes.calls.len(), 1);
    assert_eq!(proxy.calls().len(), 1);
}

// Red 9b. The pending edit/write mark carries the engine process token (event_utils.py:159-190);
// the stop gate (core.py:651-669) holds only its own actor's stop and settles a mark another
// process recorded. A refusal clears the mark only when this event armed it.
#[tokio::test]
async fn edit_write_epoch_survives_only_its_process() {
    use lifecycle_rewrite::{FixedProcess, ScriptedPasses, Seams, gate, pass, run_event, subject};

    const HELD: &str = "Rule enforced by Gobby: [edit-write-recovery]\nYour last file mutation attempt failed. Read the error and retry — do not stop.";
    let write = json!({
        "tool_name": "Write",
        "canonical_tool_kind": "write",
        "tool_input": {"file_path": "fixture/notes.txt", "content": "note"},
    });
    let allow = || ScriptedPasses::new([pass(None, Vec::new(), Vec::new())]);
    let process_a = subject(Seams::default());
    let process_b = subject(Seams {
        process: Arc::new(FixedProcess("fixture-process-b")),
        ..Seams::default()
    });

    // A matching-process write holds its own stop.
    let marked = run_event(
        &process_a,
        HookEventType::BeforeTool,
        write.clone(),
        &Map::new(),
        false,
        &mut allow(),
    )
    .await
    .expect("completed fixture write");
    assert_eq!(
        marked.eager_changes.get("edit_write_pending"),
        Some(&json!(true))
    );
    assert_eq!(
        marked.eager_changes.get("edit_write_pending_process"),
        Some(&json!("fixture-process-a"))
    );
    let held = Map::from_iter([
        ("edit_write_pending".into(), json!(true)),
        (
            "edit_write_pending_process".into(),
            json!("fixture-process-a"),
        ),
    ]);
    let stop = run_event(
        &process_a,
        HookEventType::Stop,
        json!({}),
        &held,
        false,
        &mut allow(),
    )
    .await
    .expect("completed fixture stop");
    assert_eq!(stop.response.decision, HookDecision::Block);
    assert_eq!(stop.response.reason.as_deref(), Some(HELD));
    assert_eq!(
        stop.eager_changes.get("edit_write_stop_blocks"),
        Some(&json!(1))
    );

    // After a process restart the mark's outcome is lost: the stop settles it and is allowed.
    let stale = Map::from_iter([
        ("edit_write_pending".into(), json!(true)),
        (
            "edit_write_pending_process".into(),
            json!("fixture-process-a"),
        ),
        ("edit_write_stop_blocks".into(), json!(1)),
    ]);
    let settled = run_event(
        &process_b,
        HookEventType::Stop,
        json!({}),
        &stale,
        false,
        &mut allow(),
    )
    .await
    .expect("completed fixture stop");
    assert_eq!(settled.response.decision, HookDecision::Allow);
    assert_eq!(
        settled.eager_changes.get("edit_write_pending"),
        Some(&json!(false))
    );
    assert_eq!(
        settled.eager_changes.get("edit_write_stop_blocks"),
        Some(&json!(0))
    );
    // A new write in the restarted process does not inherit the stale mark.
    let rearmed = run_event(
        &process_b,
        HookEventType::BeforeTool,
        write.clone(),
        &stale,
        false,
        &mut allow(),
    )
    .await
    .expect("completed fixture write");
    assert_eq!(
        rearmed.eager_changes.get("edit_write_pending_process"),
        Some(&json!("fixture-process-b"))
    );

    // A subagent's pending write holds only its own SubagentStop.
    let scoped = Map::from_iter([(
        "_last_blocked_scopes".into(),
        json!({"fixture-agent": {
            "edit_write_pending": true,
            "edit_write_pending_process": "fixture-process-a",
        }}),
    )]);
    let own = run_event(
        &process_a,
        HookEventType::SubagentStop,
        json!({"agent_id": "fixture-agent"}),
        &scoped,
        false,
        &mut allow(),
    )
    .await
    .expect("completed fixture subagent stop");
    assert_eq!(own.response.decision, HookDecision::Block);
    assert_eq!(own.response.reason.as_deref(), Some(HELD));
    assert_eq!(
        own.eager_changes.get("_last_blocked_scopes"),
        Some(&json!({"fixture-agent": {
            "edit_write_pending": true,
            "edit_write_pending_process": "fixture-process-a",
            "edit_write_stop_blocks": 1,
        }}))
    );
    assert_eq!(own.eager_changes.get("edit_write_pending"), None);
    for (kind, data) in [
        (
            HookEventType::SubagentStop,
            json!({"agent_id": "fixture-sibling"}),
        ),
        (HookEventType::Stop, json!({})),
    ] {
        let other = run_event(&process_a, kind, data, &scoped, false, &mut allow())
            .await
            .expect("completed fixture stop");
        assert_eq!(other.response.decision, HookDecision::Allow);
        assert_eq!(other.eager_changes.get("edit_write_pending"), None);
    }

    // A refused write keeps another write's mark; a refused write that armed it clears it.
    for (snapshot, expected) in [(held.clone(), json!(true)), (Map::new(), json!(false))] {
        let refused = run_event(
            &process_a,
            HookEventType::BeforeTool,
            write.clone(),
            &snapshot,
            false,
            &mut ScriptedPasses::new([pass(
                None,
                Vec::new(),
                vec![gate("fixture-write-gate", "Write declined")],
            )]),
        )
        .await
        .expect("completed fixture refusal");
        assert_eq!(refused.response.decision, HookDecision::Block);
        assert_eq!(
            refused.eager_changes.get("edit_write_pending"),
            Some(&expected)
        );
    }
}

// Red 9b. Each observer's exact delta over scripted reads (observer_dispatch.py:34-191 and the
// observer modules); a read error inside an observer is scoped to it.
#[tokio::test]
async fn all_six_observers_match_expected_changes() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{
        ContextConfig, Read, ReadCall, ScriptedReads, SessionRow, changed, event, observe,
    };

    let none = Map::new();
    let terminal = || {
        Read::Available(SessionRow {
            session_type: "terminal".into(),
            ..Default::default()
        })
    };

    // Native terminal hosting (observer_terminal_hosting.py:6-20).
    let start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    let (result, reads) = observe(
        ScriptedReads {
            session: terminal(),
            terminal_live: Read::Available(true),
            ..Default::default()
        },
        Kind::Terminal,
        &start,
        &none,
    )
    .await;
    assert_eq!(result, changed(json!({"native_terminal_hosted": true})));
    assert_eq!(reads, vec![ReadCall::Session, ReadCall::TerminalLive]);
    let (result, _) = observe(
        ScriptedReads {
            session: terminal(),
            terminal_live: Read::Missing,
            ..Default::default()
        },
        Kind::Terminal,
        &start,
        &none,
    )
    .await;
    assert_eq!(result, changed(json!({"native_terminal_hosted": false})));
    let (result, _) = observe(
        ScriptedReads {
            session: Read::Available(SessionRow {
                session_type: "web_chat".into(),
                ..Default::default()
            }),
            ..Default::default()
        },
        Kind::Terminal,
        &start,
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
    let (result, _) = observe(
        ScriptedReads {
            session: terminal(),
            terminal_live: Read::Unavailable,
            ..Default::default()
        },
        Kind::Terminal,
        &start,
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Failed);

    // Turn interrupt (turn_interrupt_observer.py:21-34; transcript_interrupt.py:52-97,186-197).
    let interrupted = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"[Request interrupted by user]\"}}\n";
    let stop = event(
        HookEventType::Stop,
        SessionSource::Claude,
        json!({"transcript_path": "fixture/claude.jsonl"}),
    );
    let (result, reads) = observe(
        ScriptedReads {
            transcript: Read::Available(interrupted.into()),
            ..Default::default()
        },
        Kind::Interrupt,
        &stop,
        &none,
    )
    .await;
    assert_eq!(result, changed(json!({"turn_interrupt_initiated": true})));
    assert_eq!(
        reads,
        vec![ReadCall::Transcript {
            path: "fixture/claude.jsonl".into(),
            tail: Some(256 * 1024)
        }]
    );
    let (result, _) = observe(
        ScriptedReads {
            transcript: Read::Unavailable,
            ..Default::default()
        },
        Kind::Interrupt,
        &stop,
        &none,
    )
    .await;
    assert_eq!(result, changed(json!({"turn_interrupt_initiated": false})));
    let other = event(
        HookEventType::Stop,
        SessionSource::Grok,
        json!({"transcript_path": "fixture/other.jsonl"}),
    );
    let (result, reads) = observe(ScriptedReads::default(), Kind::Interrupt, &other, &none).await;
    assert_eq!(result, changed(json!({"turn_interrupt_initiated": false})));
    assert_eq!(reads, Vec::new());
    let tool = event(HookEventType::BeforeTool, SessionSource::Claude, json!({}));
    let (result, _) = observe(ScriptedReads::default(), Kind::Interrupt, &tool, &none).await;
    assert_eq!(result, ObserverResult::Unchanged);

    // Native plan-mode reconciliation (observer_plan_mode.py:148-184, 224-273).
    let plan = event(
        HookEventType::BeforeTool,
        SessionSource::Claude,
        json!({"permission_mode": "plan"}),
    );
    let (result, reads) = observe(ScriptedReads::default(), Kind::Plan, &plan, &none).await;
    assert_eq!(
        result,
        changed(
            json!({"plan_memory_write_nudge_fired": false, "plan_mode": true, "mode_level": 0})
        )
    );
    assert_eq!(reads, Vec::new());
    let leave = event(
        HookEventType::BeforeTool,
        SessionSource::Claude,
        json!({"permission_mode": "default"}),
    );
    let planned = Map::from_iter([
        ("plan_mode".into(), json!(true)),
        ("mode_level".into(), json!(0)),
        ("chat_mode".into(), json!("normal")),
        ("plan_skill_loaded".into(), json!(true)),
    ]);
    let (result, _) = observe(ScriptedReads::default(), Kind::Plan, &leave, &planned).await;
    assert_eq!(
        result,
        changed(json!({
            "plan_skill_directive_delivered": false,
            "plan_mode": false,
            "chat_mode": "normal",
            "mode_level": 1,
            "plan_skill_loaded": false,
        }))
    );

    // Context pressure at turn start (observer_context_usage.py:83-161, 389-507).
    let usage = |used: i64| {
        Read::Available(SessionRow {
            session_type: "terminal".into(),
            context_used_tokens: Some(used),
            ..Default::default()
        })
    };
    let warn = |used: &str, warn: &str, block: &str| {
        format!(
            "Context is {used} tokens (warn {warn}; block {block}). Prepare a concise structured handoff. This warning repeats every turn and at the configured tool-call cadence."
        )
    };
    let (result, _) = observe(
        ScriptedReads {
            session: usage(210_000),
            ..Default::default()
        },
        Kind::Context,
        &start,
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "_context_usage_turn_seq": 1,
            "turns_since_compact": 1,
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_block_message": "",
            "context_compact_guidance_kind": "warn",
            "context_compact_guidance_message": warn("210k", "200k", "256k"),
        }))
    );
    let (result, _) = observe(
        ScriptedReads {
            session: usage(120_000),
            config: Some(ContextConfig {
                warn_tokens: Some(100_000),
                block_tokens: Some(150_000),
                ..Default::default()
            }),
            ..Default::default()
        },
        Kind::Context,
        &start,
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "_context_usage_turn_seq": 1,
            "turns_since_compact": 1,
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_block_message": "",
            "context_compact_guidance_kind": "warn",
            "context_compact_guidance_message": warn("120k", "100k", "150k"),
        }))
    );
    // A failed session read leaves every variable untouched (:110-112).
    let (result, _) = observe(
        ScriptedReads {
            session: Read::Unavailable,
            ..Default::default()
        },
        Kind::Context,
        &start,
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);

    // Shell commit output (observer_commits.py:145-186); no working directory, so no git read.
    let commit = |output: &str| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({
                "tool_name": "Bash",
                "tool_input": {"command": "git commit -m fixture"},
                "tool_output": output,
            }),
        )
    };
    let (result, reads) = observe(
        ScriptedReads::default(),
        Kind::Commit,
        &commit("[fixture abc1234] fixture\n 1 file changed"),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({"task_has_commits": true, "_found_work_fix_commit_turn": true}))
    );
    assert_eq!(reads, Vec::new());
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Commit,
        &commit("nothing to commit, working tree clean"),
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);

    // MCP call metadata (observer_mcp.py:21-48, 266-366).
    let mcp = |output: serde_json::Value| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"mcp_server": "fixture-server", "mcp_tool": "fixture-tool", "tool_output": output}),
        )
    };
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &mcp(json!({"result": {"ok": true, "nested": [1]}})),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"fixture-server": ["fixture-tool"]},
            "mcp_results": {"fixture-server": {"fixture-tool": {"ok": true}}},
        }))
    );
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &mcp(json!({"error": "fixture failure"})),
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
}

// Red 9b. The Codex collaboration mode comes from the stored transcript through the read
// seam, with the stored path passed as recorded (observer_plan_mode.py:64-145, 276-317).
#[tokio::test]
async fn node_transcript_plan_observation_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ReadCall, ScriptedReads, SessionRow, changed, event, observe};

    let session = || {
        Read::Available(SessionRow {
            session_type: "terminal".into(),
            transcript_path: Some("fixture/node/rollout.jsonl".into()),
            ..Default::default()
        })
    };
    let rollout = concat!(
        "{\"type\":\"turn_context\",\"payload\":{\"collaboration_mode\":{\"mode\":\"default\"}}}\n",
        "{\"type\":\"turn_context\",\"payload\":{\"collaboration_mode\":{\"mode\":\"plan\"}}}\n",
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n",
    );
    let start = event(HookEventType::BeforeAgent, SessionSource::Codex, json!({}));
    let none = Map::new();
    let trace = vec![
        ReadCall::Session,
        ReadCall::Transcript {
            path: "fixture/node/rollout.jsonl".into(),
            tail: None,
        },
    ];

    // Available: the newest turn_context wins.
    let (result, reads) = observe(
        ScriptedReads {
            session: session(),
            transcript: Read::Available(rollout.into()),
            ..Default::default()
        },
        Kind::Plan,
        &start,
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(
            json!({"plan_memory_write_nudge_fired": false, "plan_mode": true, "mode_level": 0})
        )
    );
    assert_eq!(reads, trace);

    // Missing and unavailable transcripts fall through alike to no resolved mode.
    for transcript in [Read::Missing, Read::Unavailable] {
        let (result, reads) = observe(
            ScriptedReads {
                session: session(),
                transcript,
                ..Default::default()
            },
            Kind::Plan,
            &start,
            &none,
        )
        .await;
        assert_eq!(result, ObserverResult::Unchanged);
        assert_eq!(reads, trace);
    }

    // A non-Codex source never reads the transcript.
    let claude = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    let (_, reads) = observe(
        ScriptedReads {
            session: session(),
            transcript: Read::Available(rollout.into()),
            ..Default::default()
        },
        Kind::Plan,
        &claude,
        &none,
    )
    .await;
    assert_eq!(reads, vec![ReadCall::Session]);
}

// Red 9b. Nine approved corpus rows (coordinator 4797ae66) over RuleEngine.evaluate's
// hardcoded order (core.py:274-700). The scripted pass records the triggers and the variable
// snapshot it receives, which is the state after the lifecycle's own updates.
#[tokio::test]
async fn lifecycle_corpus_matches_order_overrides_and_agent_recovery() {
    use gobby_workflows::event::SessionSource;
    use lifecycle_rewrite::{Seams, subject as seams_subject};
    use observer_reads::event;

    let lifecycle = seams_subject(Seams::default());
    let vars = |value: serde_json::Value| value.as_object().cloned().expect("fixture object");
    let gated = || ScriptedPass {
        gates: vec![NoteGate {
            name: "fixture-stop-gate".into(),
            reason: "Stop declined".into(),
        }],
        ..Default::default()
    };

    // R1 alias triggers (event_utils.py:125-154; compact bypass core.py:289-300).
    for (kind, source, expected) in [
        (
            HookEventType::BeforeAgent,
            SessionSource::Claude,
            vec![RuleTriggerEvent::TurnStart, RuleTriggerEvent::BeforeAgent],
        ),
        (
            HookEventType::AfterAgent,
            SessionSource::Claude,
            vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::AfterAgent],
        ),
        (
            HookEventType::PostCompact,
            SessionSource::Grok,
            vec![
                RuleTriggerEvent::PostCompact,
                RuleTriggerEvent::SessionStart,
            ],
        ),
    ] {
        let mut pass = ScriptedPass::default();
        run_case(
            &lifecycle,
            &event(kind, source, json!({})),
            &Map::new(),
            &mut pass,
        )
        .await
        .expect("completed fixture alias");
        assert_eq!(pass.reads[0].triggers, expected);
    }
    let mut pass = ScriptedPass::default();
    run_case(
        &lifecycle,
        &event(HookEventType::Stop, SessionSource::Claude, json!({})),
        &vars(json!({"_compact_turn_end_bypass_pending": true})),
        &mut pass,
    )
    .await
    .expect("completed fixture compact stop");
    assert_eq!(pass.reads[0].triggers, vec![RuleTriggerEvent::Stop]);
    assert_eq!(
        pass.reads[0]
            .variables
            .get("_compact_turn_end_bypass_pending"),
        Some(&json!(false))
    );

    // R2 initial discovery (core.py:467-479) and R3 turn-start reset (core.py:458-466).
    let start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    let mut pass = ScriptedPass::default();
    let first = run_case(
        &lifecycle,
        &start,
        &vars(json!({
            "consecutive_tool_blocks": 2,
            "tool_block_pending": true,
            "stop_attempts": 3,
            "_block_reasons_shown": ["fixture"],
        })),
        &mut pass,
    )
    .await
    .expect("completed fixture turn start");
    assert_eq!(
        first.response.metadata.get("mcp_calls"),
        Some(&json!([{
            "server": "_proxy",
            "tool": "list_mcp_servers",
            "arguments": {"name_filter": "gobby-*"},
            "inject_result": true,
        }]))
    );
    let seen = &pass.reads[0].variables;
    assert_eq!(seen.get("servers_listed"), Some(&json!(true)));
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(0)));
    assert_eq!(seen.get("tool_block_pending"), Some(&json!(false)));
    assert_eq!(seen.get("stop_attempts"), Some(&json!(0)));
    assert_eq!(seen.get("_block_reasons_shown"), Some(&json!([])));
    let mut pass = ScriptedPass::default();
    let again = run_case(
        &lifecycle,
        &start,
        &vars(json!({
            "servers_listed": true,
            "stop_attempts": 3,
            "_blocked_turn_end_pending": true,
        })),
        &mut pass,
    )
    .await
    .expect("completed fixture turn start");
    assert_eq!(again.response.metadata.get("mcp_calls"), None);
    let seen = &pass.reads[0].variables;
    assert_eq!(seen.get("stop_attempts"), Some(&json!(3)));
    assert_eq!(seen.get("_blocked_turn_end_pending"), None);

    // R6 catastrophic bypass, self-clearing (core.py:627-636).
    let stop = event(HookEventType::Stop, SessionSource::Claude, json!({}));
    for (claimed, decision) in [(false, HookDecision::Allow), (true, HookDecision::Block)] {
        let mut pass = gated();
        let result = run_case(
            &lifecycle,
            &stop,
            &vars(json!({"force_allow_stop": true, "task_claimed": claimed})),
            &mut pass,
        )
        .await
        .expect("completed fixture bypass");
        assert_eq!(result.response.decision, decision);
        assert_eq!(
            pass.reads[0].variables.get("force_allow_stop"),
            Some(&json!(false))
        );
    }

    // R7 tool failure at the actor's own stop, self-clearing (core.py:640-646).
    const FAILED: &str = "Rule enforced by Gobby: [tool-failure-recovery]\nA tool just failed. Read the error and recover — do not stop.";
    let mut pass = ScriptedPass::default();
    let held = run_case(
        &lifecycle,
        &stop,
        &vars(json!({"tool_block_pending": true})),
        &mut pass,
    )
    .await
    .expect("completed fixture failure stop");
    assert_eq!(held.response.decision, HookDecision::Block);
    assert_eq!(held.response.reason.as_deref(), Some(FAILED));
    assert_eq!(
        pass.reads[0].variables.get("tool_block_pending"),
        Some(&json!(false))
    );
    let mut pass = ScriptedPass::default();
    let own = run_case(
        &lifecycle,
        &event(
            HookEventType::SubagentStop,
            SessionSource::Claude,
            json!({"agent_id": "fixture-agent"}),
        ),
        &vars(json!({"_last_blocked_scopes": {"fixture-agent": {"tool_block_pending": true}}})),
        &mut pass,
    )
    .await
    .expect("completed fixture subagent failure stop");
    assert_eq!(own.response.decision, HookDecision::Block);
    assert_eq!(own.response.reason.as_deref(), Some(FAILED));
    assert_eq!(
        pass.reads[0].variables.get("_last_blocked_scopes"),
        Some(&json!({"fixture-agent": {"tool_block_pending": false}}))
    );

    // R8 response-batched denials and the scoped tool (core.py:427-447, 453-456; block_batching.py).
    let retry = |source| {
        event(
            HookEventType::BeforeTool,
            source,
            json!({"tool_name": "Bash", "tool_input": {"command": "fixture"}}),
        )
    };
    let denied = vars(json!({"_last_blocked_tool": "Bash", "consecutive_tool_blocks": 1}));
    // A CLI with a batch boundary charges one attempt per response.
    let mut pass = ScriptedPass::default();
    run_case(
        &lifecycle,
        &retry(SessionSource::Claude),
        &denied,
        &mut pass,
    )
    .await
    .expect("completed fixture retry");
    let charged = pass.reads[0].variables.clone();
    assert_eq!(charged.get("consecutive_tool_blocks"), Some(&json!(2)));
    assert_eq!(
        charged.get("_last_blocked_batch_counted"),
        Some(&json!(true))
    );
    let mut pass = ScriptedPass::default();
    run_case(
        &lifecycle,
        &retry(SessionSource::Claude),
        &charged,
        &mut pass,
    )
    .await
    .expect("completed fixture sibling");
    assert_eq!(
        pass.reads[0].variables.get("consecutive_tool_blocks"),
        Some(&json!(2))
    );
    let mut pass = ScriptedPass::default();
    run_case(
        &lifecycle,
        &event(
            HookEventType::PostToolBatch,
            SessionSource::Claude,
            json!({}),
        ),
        &charged,
        &mut pass,
    )
    .await
    .expect("completed fixture batch close");
    assert_eq!(
        pass.reads[0].variables.get("_last_blocked_batch_counted"),
        Some(&json!(false))
    );
    // Without a batch boundary every denial counts.
    let mut pass = ScriptedPass::default();
    run_case(&lifecycle, &retry(SessionSource::Codex), &denied, &mut pass)
        .await
        .expect("completed fixture retry");
    let counted = pass.reads[0].variables.clone();
    assert_eq!(counted.get("consecutive_tool_blocks"), Some(&json!(2)));
    assert_eq!(counted.get("_last_blocked_batch_counted"), None);
    let mut pass = ScriptedPass::default();
    run_case(
        &lifecycle,
        &retry(SessionSource::Codex),
        &counted,
        &mut pass,
    )
    .await
    .expect("completed fixture retry");
    assert_eq!(
        pass.reads[0].variables.get("consecutive_tool_blocks"),
        Some(&json!(3))
    );
    // A different tool resets the count.
    let mut pass = ScriptedPass::default();
    run_case(
        &lifecycle,
        &event(
            HookEventType::BeforeTool,
            SessionSource::Claude,
            json!({"tool_name": "Read", "tool_input": {"file_path": "fixture/notes.txt"}}),
        ),
        &denied,
        &mut pass,
    )
    .await
    .expect("completed fixture other tool");
    assert_eq!(
        pass.reads[0].variables.get("consecutive_tool_blocks"),
        Some(&json!(0))
    );

    // R9 after-tool recovery (core.py:673-674, 693-695; evaluation.py:270-291).
    let pending = vars(json!({
        "edit_write_pending": true,
        "edit_write_pending_process": "fixture-process-a",
    }));
    let mut failed = event(
        HookEventType::AfterTool,
        SessionSource::Claude,
        json!({"tool_name": "Write", "canonical_tool_kind": "write", "tool_output": "fixture error"}),
    );
    failed.metadata = vars(json!({"is_failure": true}));
    let mut pass = ScriptedPass::default();
    run_case(&lifecycle, &failed, &pending, &mut pass)
        .await
        .expect("completed fixture failure");
    let after_failure = pass.reads[0].variables.clone();
    assert_eq!(after_failure.get("tool_block_pending"), Some(&json!(true)));
    assert_eq!(after_failure.get("edit_write_pending"), Some(&json!(true)));
    // A parallel non-write success keeps the mark a failure left.
    let mut read_ok = event(
        HookEventType::AfterTool,
        SessionSource::Claude,
        json!({"tool_name": "Read", "tool_output": "fixture"}),
    );
    read_ok.metadata = vars(json!({"is_failure": false}));
    let mut pass = ScriptedPass::default();
    run_case(&lifecycle, &read_ok, &after_failure, &mut pass)
        .await
        .expect("completed fixture success");
    let seen = &pass.reads[0].variables;
    assert_eq!(seen.get("tool_block_pending"), Some(&json!(false)));
    assert_eq!(seen.get("edit_write_pending"), Some(&json!(true)));
    // A successful write clears it.
    let mut written = event(
        HookEventType::AfterTool,
        SessionSource::Claude,
        json!({"tool_name": "Write", "canonical_tool_kind": "write", "tool_output": "ok"}),
    );
    written.metadata = vars(json!({"is_failure": false}));
    let mut pass = ScriptedPass::default();
    run_case(&lifecycle, &written, &after_failure, &mut pass)
        .await
        .expect("completed fixture write success");
    let seen = &pass.reads[0].variables;
    assert_eq!(seen.get("edit_write_pending"), Some(&json!(false)));
    assert_eq!(seen.get("edit_write_stop_blocks"), Some(&json!(0)));
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(0)));

    // R10 no state transfer between parent, sibling and subagent batches
    // (core.py:419-425; block_batching.py:27-93).
    let shared = vars(json!({
        "_last_blocked_tool": "Bash",
        "consecutive_tool_blocks": 1,
        "_last_blocked_scopes": {"fixture-agent": {
            "_last_blocked_tool": "Bash",
            "consecutive_tool_blocks": 1,
        }},
    }));
    let mut pass = ScriptedPass::default();
    run_case(
        &lifecycle,
        &event(
            HookEventType::BeforeTool,
            SessionSource::Claude,
            json!({"agent_id": "fixture-sibling", "tool_name": "Bash", "tool_input": {"command": "fixture"}}),
        ),
        &shared,
        &mut pass,
    )
    .await
    .expect("completed fixture sibling tool");
    let seen = &pass.reads[0].variables;
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(1)));
    assert_eq!(
        seen["_last_blocked_scopes"]["fixture-agent"],
        json!({"_last_blocked_tool": "Bash", "consecutive_tool_blocks": 1})
    );
    let mut pass = ScriptedPass::default();
    run_case(
        &lifecycle,
        &event(
            HookEventType::BeforeTool,
            SessionSource::Claude,
            json!({"agent_id": "fixture-agent", "tool_name": "Bash", "tool_input": {"command": "fixture"}}),
        ),
        &shared,
        &mut pass,
    )
    .await
    .expect("completed fixture subagent tool");
    let seen = &pass.reads[0].variables;
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(1)));
    assert_eq!(
        seen["_last_blocked_scopes"]["fixture-agent"]["consecutive_tool_blocks"],
        json!(2)
    );

    // R11 a pending handoff delivery allows the turn end (evaluation.py:547-551, 864-871).
    let mut pass = gated();
    let handoff = run_case(
        &lifecycle,
        &stop,
        &vars(json!({"_handoff_turn_end_pending": true})),
        &mut pass,
    )
    .await
    .expect("completed fixture handoff stop");
    assert_eq!(handoff.response.decision, HookDecision::Allow);
}
