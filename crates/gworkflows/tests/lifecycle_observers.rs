#[path = "support/current_step.rs"]
mod current_step;
#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;
#[path = "support/observer_reads.rs"]
pub mod observer_reads;
#[path = "support/refusal_audit.rs"]
mod refusal_audit;
#[path = "support/staged_delivery.rs"]
mod staged_delivery;
#[path = "support/step_verdict.rs"]
mod step_verdict;
#[path = "support/target_task_projection.rs"]
mod target_task_projection;

use std::sync::Arc;

use driver_cases::{DriverLifecycle, LifecycleContext, PassMode, PassRunner};
use gobby_core::route_family::BoxFut;
use gobby_workflows::definitions::RuleTriggerEvent;
use gobby_workflows::engine::driver::{DriverError, DriverOutcome};
use gobby_workflows::engine::pass::PassOutcome;
use gobby_workflows::event::{HookDecision, HookEventType};
use lifecycle_fixtures::{
    NoteGate, ObservationKind as Kind, ObserverResult, ScriptedObservers, ScriptedPass, hook, note,
    run_case, subject,
};
use serde_json::{Map, json};

mod observer_read_deadline {
    use super::*;
    use crate::observer_reads::{
        Read, ReadCall, ScriptedReads, SessionRow, deadline_read, observers,
    };

    async fn before_agent(
        session: Read<SessionRow>,
    ) -> (Result<HookDecision, DriverError>, usize, Vec<ReadCall>) {
        let reads = Arc::new(ScriptedReads {
            session,
            ..Default::default()
        });
        let lifecycle = subject(observers(reads.clone()));
        let mut pass = ScriptedPass::default();
        let result = run_case(
            &lifecycle,
            &hook(HookEventType::BeforeAgent),
            &Map::new(),
            &mut pass,
        )
        .await;
        (
            result.map(|outcome| outcome.response.decision),
            pass.reads.len(),
            reads.calls(),
        )
    }

    #[tokio::test]
    async fn native_session_read_deadline_aborts_before_rule_pass() {
        let (decision, passes, calls) = before_agent(deadline_read()).await;
        assert_eq!(decision, Err(DriverError::DeadlineExceeded));
        assert_eq!(passes, 0);
        assert_eq!(calls, [ReadCall::Session]);
    }

    #[tokio::test]
    async fn native_unavailable_session_read_keeps_rule_pass() {
        let (decision, passes, calls) = before_agent(Read::Unavailable).await;
        assert_eq!(decision, Ok(HookDecision::Allow));
        assert_eq!(passes, 1);
        assert!(calls.contains(&ReadCall::Session));
    }
}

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
        red9d_turn_start(json!({"fixture_observation": "new"}))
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
            (HookEventType::AfterTool, Kind::TaskClaim),
            (HookEventType::AfterTool, Kind::Commit),
            (HookEventType::AfterTool, Kind::Mcp),
            (HookEventType::AfterTool, Kind::FoundWork),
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
        (
            Kind::TaskBindings,
            note("fixture_bindings", json!("cleared")),
        ),
        (Kind::TurnPrompt, note("fixture_prompt", json!("prompt"))),
        (Kind::Plan, ObserverResult::Failed),
        (
            Kind::TaskClaim,
            ObserverResult::ClaimObserved {
                delta: Map::from_iter([("fixture_claim".into(), json!("observed"))]),
                task_id: "fixture-task-claim".into(),
            },
        ),
        (Kind::Commit, note("fixture_commit", json!("commit note"))),
        (Kind::Mcp, note("fixture_mcp", json!("ordinary metadata"))),
        (
            Kind::FoundWork,
            note("fixture_found_work", json!("activity")),
        ),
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
            Kind::TaskBindings,
            Kind::TurnPrompt,
            Kind::Plan,
            Kind::Context,
            Kind::Interrupt,
            Kind::Plan,
            Kind::TaskClaim,
            Kind::Commit,
            Kind::Mcp,
            Kind::FoundWork,
            Kind::Context
        ]
    );
    assert_eq!(
        reads[1].variables.get("fixture_interrupt"),
        Some(&json!("first"))
    );
    assert_eq!(
        reads[3].variables.get("fixture_bindings"),
        Some(&json!("cleared"))
    );
    assert_eq!(
        reads[4].variables.get("fixture_prompt"),
        Some(&json!("prompt"))
    );
    assert_eq!(
        reads[5].variables.get("fixture_terminal"),
        Some(&json!("terminal"))
    );
    assert_eq!(
        reads[9].variables.get("fixture_claim"),
        Some(&json!("observed"))
    );
    assert_eq!(
        reads[10].variables.get("fixture_commit"),
        Some(&json!("commit note"))
    );
    assert_eq!(
        reads[12].variables.get("fixture_found_work"),
        Some(&json!("activity"))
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
        red9d_turn_start(json!({
            "fixture_interrupt": "first",
            "fixture_terminal": "terminal",
            "fixture_bindings": "cleared",
            "fixture_prompt": "prompt",
            "fixture_context": "last",
        }))
    );
    assert_eq!(
        second.eager_changes,
        red9d_after_tool_reset(json!({
            "fixture_interrupt": "first",
            "fixture_claim": "observed",
            "fixture_commit": "commit note",
            "fixture_mcp": "ordinary metadata",
            "fixture_found_work": "activity",
            "fixture_context": "last",
            "_gobby_feedback_survey_active": false,
        }))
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
        vec![
            Kind::Interrupt,
            Kind::Terminal,
            Kind::TaskBindings,
            Kind::TurnPrompt,
            Kind::Plan
        ]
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
            // evaluation.py:396-406: the block's verbose-once signature lands in its own scope.
            "_block_reasons_shown": ["edit-write-recovery:b9603a84c440638d"],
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
    let mut stop = event(
        HookEventType::Stop,
        SessionSource::Claude,
        json!({"transcript_path": "fixture/claude.jsonl"}),
    );
    stop.metadata
        .insert("_platform_session_id".into(), json!(uuid::Uuid::nil()));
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
            session_id: observer_reads::FIXTURE_SESSION,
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

    // A native web chat names its mode with every tool call, because it can change inside a
    // turn. Neither the provider's payload nor a variable replaces it.
    let chat_tool = |mode: &str, data: serde_json::Value| {
        let mut tool = event(HookEventType::BeforeTool, SessionSource::Claude, data);
        tool.metadata = Map::from_iter([
            ("session_type".into(), json!("web_chat")),
            ("chat_mode".into(), json!(mode)),
        ]);
        tool
    };
    let entered = chat_tool(
        "plan",
        json!({"permission_mode": "default", "chat_mode": "normal"}),
    );
    let unplanned = Map::from_iter([
        ("plan_mode".into(), json!(false)),
        ("mode_level".into(), json!(1)),
        ("chat_mode".into(), json!("normal")),
    ]);
    let (result, reads) = observe(ScriptedReads::default(), Kind::Plan, &entered, &unplanned).await;
    assert_eq!(
        result,
        changed(
            json!({"plan_memory_write_nudge_fired": false, "plan_mode": true, "mode_level": 0})
        )
    );
    assert_eq!(reads, Vec::new());
    let left = chat_tool("normal", json!({"permission_mode": "plan"}));
    let (result, _) = observe(ScriptedReads::default(), Kind::Plan, &left, &planned).await;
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
            "context_compact_guidance_message": warn("210k", "200k", "225k"),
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
    let mut start = event(HookEventType::BeforeAgent, SessionSource::Codex, json!({}));
    start
        .metadata
        .insert("_platform_session_id".into(), json!(uuid::Uuid::nil()));
    let none = Map::new();
    let trace = vec![
        ReadCall::Session,
        ReadCall::Transcript {
            session_id: observer_reads::FIXTURE_SESSION,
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
            vec![RuleTriggerEvent::AfterAgent],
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
    assert!(!seen.contains_key("servers_listed"));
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
// Red 9c. Branches of the six native observers that red 9b leaves unpinned. Every expected
// value is the exact write-set the Python observer assigns, cited by path:line under
// src/gobby/. At red, `observer_reads::observers` binds `ScriptedObservers::default()`, which
// answers `Unchanged` with no reads.

fn red9c_warn(used: &str, warn: &str, block: &str) -> String {
    // workflows/observer_context_usage.py:489-496.
    format!(
        "Context is {used} tokens (warn {warn}; block {block}). Prepare a concise structured handoff. This warning repeats every turn and at the configured tool-call cadence."
    )
}

fn red9c_block(used: &str, warn: &str, block: &str) -> String {
    // workflows/observer_context_usage.py:499-507.
    format!(
        "Context is {used} tokens (warn {warn}; block {block}). Tool use is blocked until a handoff compacts the session. Call get_tool_schema(server_name=\"gobby-sessions\", tool_name=\"feedback\"), then gobby-sessions:feedback with observations=[] when there is nothing to report. Then call set_handoff last with a bounded handoff."
    )
}

fn red9c_vars(value: serde_json::Value) -> Map<String, serde_json::Value> {
    value.as_object().cloned().expect("fixture object")
}

// Red 9c. Skill instruction ledgers (workflows/observer_mcp.py:21-48, 51-263).
#[tokio::test]
async fn mcp_skill_ledgers_match_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe};

    let skills = |tool: &str, output: serde_json::Value, input: serde_json::Value| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"mcp_server": "gobby-skills", "mcp_tool": tool, "tool_output": output, "tool_input": input}),
        )
    };
    let none = Map::new();

    // A completed get_skill page credits the skill name (:59-73, :149-178). The result's
    // mappings are dropped from its summary (:359-365).
    let loaded = skills(
        "get_skill",
        json!({"result": {"skill": {"name": "fixture-skill", "content": "body"}, "page": {"complete": true, "next_cursor": null}}}),
        json!({}),
    );
    let (result, _) = observe(ScriptedReads::default(), Kind::Mcp, &loaded, &none).await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"gobby-skills": ["get_skill"]},
            "mcp_results": {"gobby-skills": {"get_skill": {}}},
            "loaded_skills": ["fixture-skill"],
        }))
    );

    // A held truthy non-list ledger becomes a one-item list before the append (:68-73).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &loaded,
        &red9c_vars(json!({"loaded_skills": "fixture-held"})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"gobby-skills": ["get_skill"]},
            "mcp_results": {"gobby-skills": {"get_skill": {}}},
            "loaded_skills": ["fixture-held", "fixture-skill"],
        }))
    );

    // An incomplete page credits nothing (:160-163).
    let partial = skills(
        "get_skill",
        json!({"result": {"skill": {"name": "fixture-skill", "content": "body"}, "page": {"complete": true, "next_cursor": "c1"}}}),
        json!({}),
    );
    let (result, _) = observe(ScriptedReads::default(), Kind::Mcp, &partial, &none).await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"gobby-skills": ["get_skill"]},
            "mcp_results": {"gobby-skills": {"get_skill": {}}},
        }))
    );

    // get_skill_file credits the reference identity (:181-193;
    // skills/instruction_requirements.py:22-41).
    let reference = |path: &str| {
        skills(
            "get_skill_file",
            json!({"result": {"file": {"skill_name": "fixture-skill", "path": path, "content": "x"}, "page": {"complete": true}}}),
            json!({}),
        )
    };
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &reference("references/fixture.md"),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"gobby-skills": ["get_skill_file"]},
            "mcp_results": {"gobby-skills": {"get_skill_file": {}}},
            "loaded_skill_references": ["fixture-skill:references/fixture.md"],
        }))
    );
    // A path outside references/ is not an identity (instruction_requirements.py:31-40).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &reference("notes/fixture.md"),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"gobby-skills": ["get_skill_file"]},
            "mcp_results": {"gobby-skills": {"get_skill_file": {}}},
        }))
    );

    // A batch page credits only identities whose content ends with their end marker, and
    // records unavailable identities (:77-96, :107-137).
    let batch = skills(
        "get_skill",
        json!({"result": {
            "instructions": [
                {"identity": "fixture-skill", "content": "text<!-- end: fixture-skill -->\n"},
                {"identity": "fixture-skill:references/a.md", "content": "no marker"},
            ],
            "page": {"completed": ["fixture-skill", "fixture-skill:references/a.md"]},
            "unavailable": [{"identity": "fixture-missing"}, {"identity": ""}],
        }}),
        json!({}),
    );
    let (result, _) = observe(ScriptedReads::default(), Kind::Mcp, &batch, &none).await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"gobby-skills": ["get_skill"]},
            "mcp_results": {"gobby-skills": {"get_skill": {}}},
            "loaded_skills": ["fixture-skill"],
            "unavailable_instructions": ["fixture-missing"],
        }))
    );

    // An untracked (failed) call records a claimed-task extra the server reports missing
    // (:42-48, :196-263).
    let missing = skills(
        "get_skill",
        json!({"error": "fixture failure", "error_code": "not_found"}),
        json!({"arguments": {"name": "fixture-extra"}}),
    );
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &missing,
        &red9c_vars(json!({"claimed_task_extra_skills": ["fixture-extra"]})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({"unresolvable_claimed_task_extra_skills": ["fixture-extra"]}))
    );
    // Born-passing: a name that is not a claimed extra writes nothing (:207-208).
    let (result, _) = observe(ScriptedReads::default(), Kind::Mcp, &missing, &none).await;
    assert_eq!(result, ObserverResult::Unchanged);
}

// Red 9c. MCP result summaries and their bounds (workflows/observer_mcp.py:266-386).
#[tokio::test]
async fn mcp_result_caps_match_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe};

    let call = |server: &str, output: serde_json::Value| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"mcp_server": server, "mcp_tool": "fixture-tool", "tool_output": output}),
        )
    };
    let none = Map::new();

    // Failure fields first, then keys in order, at most 16 (:349-358).
    let mut wide = Map::new();
    for index in 0..20 {
        wide.insert(format!("fixture-{index:02}"), json!(index));
    }
    wide.insert("status".into(), json!("ok"));
    wide.insert("success".into(), json!(true));
    let mut summary = Map::from_iter([
        ("success".to_owned(), json!(true)),
        ("status".to_owned(), json!("ok")),
    ]);
    for index in 0..14 {
        summary.insert(format!("fixture-{index:02}"), json!(index));
    }
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call("fixture-server", json!({"result": wide})),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"fixture-server": ["fixture-tool"]},
            "mcp_results": {"fixture-server": {"fixture-tool": summary}},
        }))
    );

    // Strings over 256 characters, names over 128 and containers are dropped (:357-365).
    let mut bounded = Map::new();
    bounded.insert("fixture-long".into(), json!("x".repeat(257)));
    bounded.insert("fixture-edge".into(), json!("y".repeat(256)));
    bounded.insert("k".repeat(129), json!(1));
    bounded.insert("fixture-list".into(), json!([1]));
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call("fixture-server", json!({"result": bounded})),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"fixture-server": ["fixture-tool"]},
            "mcp_results": {"fixture-server": {"fixture-tool": {"fixture-edge": "y".repeat(256)}}},
        }))
    );

    // A non-mapping result summarizes to {}; a non-mapping output has no result (:277-287,
    // :344-347).
    for (output, expected) in [
        (json!({"result": "fixture text"}), json!({})),
        (json!("fixture plain"), json!(null)),
    ] {
        let (result, _) = observe(
            ScriptedReads::default(),
            Kind::Mcp,
            &call("fixture-server", output),
            &none,
        )
        .await;
        assert_eq!(
            result,
            changed(json!({
                "mcp_calls": {"fixture-server": ["fixture-tool"]},
                "mcp_results": {"fixture-server": {"fixture-tool": expected}},
            }))
        );
    }

    // A call already held in mcp_calls is not reassigned; only the summary is (:294-308, :329).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call("fixture-server", json!({"result": {"ok": true}})),
        &red9c_vars(json!({"mcp_calls": {"fixture-server": ["fixture-tool"]}})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({"mcp_results": {"fixture-server": {"fixture-tool": {"ok": true}}}}))
    );

    // A server name over 128 characters is tracked without a summary (:310-314).
    let long_server = "s".repeat(129);
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call(&long_server, json!({"result": {"ok": true}})),
        &none,
    )
    .await;
    let calls = Map::from_iter([(long_server.clone(), json!(["fixture-tool"]))]);
    assert_eq!(result, changed(json!({"mcp_calls": calls})));

    // Past 64 summaries the oldest are evicted, and an emptied server is removed (:369-386).
    let mut older = Map::new();
    for index in 0..63 {
        older.insert(format!("fixture-tool-{index}"), json!(null));
    }
    let held = json!({"mcp_results": {
        "fixture-a": {"fixture-oldest": null},
        "fixture-b": older.clone(),
    }});
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call("fixture-c", json!({"result": {"ok": true}})),
        &red9c_vars(held),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"fixture-c": ["fixture-tool"]},
            "mcp_results": {"fixture-b": older, "fixture-c": {"fixture-tool": {"ok": true}}},
        }))
    );
    // Within one server the first-inserted summary goes first.
    let mut full = Map::new();
    for index in 0..64 {
        full.insert(format!("fixture-tool-{index}"), json!(null));
    }
    let mut kept = full.clone();
    kept.remove("fixture-tool-0");
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call("fixture-c", json!({"result": {"ok": true}})),
        &red9c_vars(json!({"mcp_results": {"fixture-a": full}})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"fixture-c": ["fixture-tool"]},
            "mcp_results": {"fixture-a": kept, "fixture-c": {"fixture-tool": {"ok": true}}},
        }))
    );

    // Born-passing: a payload failure is not tracked (:280-292).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call("fixture-server", json!({"success": false})),
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
}

// Red 9c. The handoff epoch at an after-tool event
// (workflows/observer_context_usage.py:164-241, 244-354).
#[tokio::test]
async fn handoff_epoch_mid_turn_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ReadCall, ScriptedReads, SessionRow, changed, event, observe};

    let sessions = |tool: &str, output: serde_json::Value, input: serde_json::Value| {
        let mut hook = event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"mcp_server": "gobby-sessions", "mcp_tool": tool, "tool_output": output, "tool_input": input}),
        );
        // A provider success, normalized into data by the shell observer before :265
        // (workflows/observer_utils.py:76-89).
        hook.metadata.insert("is_failure".into(), json!(false));
        hook
    };
    let none = Map::new();

    // get_handoff found resets the epoch (:259-262, :347-354); the band then reads no usage.
    let (result, reads) = observe(
        ScriptedReads::default(),
        Kind::Context,
        &sessions(
            "get_handoff",
            json!({"success": true, "result": {"found": true}}),
            json!({}),
        ),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_tool_calls_since_nudge": 0,
            "context_compact_block_message": "",
            "context_compact_handoff_unavailable": false,
            "context_compact_handoff_delivery_failures": 0,
            "context_compact_unknown_announced": false,
            "context_compact_handoff_result": null,
        }))
    );
    assert_eq!(reads, vec![ReadCall::Session]);

    // A non-retryable compaction failure marks the handoff unavailable and announces the
    // failure message once (:213-241, :292-301, :510-517).
    let (result, _) = observe(
        ScriptedReads {
            session: Read::Available(SessionRow {
                context_used_tokens: Some(210_000),
                ..Default::default()
            }),
            ..Default::default()
        },
        Kind::Context,
        &sessions(
            "set_handoff",
            json!({"success": true, "result": {"compacted": false, "reason": "fixture reason", "error_code": "no_compaction_command"}}),
            json!({}),
        ),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "warn",
            "context_compact_guidance_message": "Context is 210k tokens. set_handoff could not compact (fixture reason). Hand off manually or run the CLI's own compact command.",
            "context_compact_handoff_result": null,
            "context_compact_handoff_unavailable": true,
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 0,
        }))
    );

    // A pending clear-session attempt gates the band to none without a session read
    // (:191-194, :303-309, :327-344).
    let (result, reads) = observe(
        ScriptedReads::default(),
        Kind::Context,
        &sessions(
            "set_handoff",
            json!({"success": true, "result": {"queued": true, "command_sent": true, "reason": "", "error": "fixture error"}}),
            json!({"arguments": {"clear_session": true}}),
        ),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_handoff_result": {"compacted": null, "reason": "fixture error", "attempt_pending": true},
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 0,
        }))
    );
    assert_eq!(reads, Vec::new());

    // A provider failure records nothing (:265-266); the band still reads no usage.
    let mut failed = sessions(
        "set_handoff",
        json!({"success": true, "result": {"compacted": true}}),
        json!({}),
    );
    failed.metadata.insert("is_failure".into(), json!(true));
    let (result, _) = observe(ScriptedReads::default(), Kind::Context, &failed, &none).await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
        }))
    );
}

// Red 9c. The handoff gate at turn start (workflows/observer_context_usage.py:83-161).
#[tokio::test]
async fn handoff_epoch_turn_start_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe};

    let start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    let reset = json!({
        "context_compact_guidance_kind": "",
        "context_compact_guidance_message": "",
        "context_compact_mid_turn_pressure_band": "none",
        "context_compact_tool_calls_since_nudge": 0,
        "context_compact_block_message": "",
        "context_compact_handoff_unavailable": false,
        "context_compact_handoff_delivery_failures": 0,
        "context_compact_unknown_announced": false,
        "context_compact_handoff_result": null,
    });

    // A failed handoff with retry guidance announces it and clears the result (:119-127).
    let (result, reads) = observe(
        ScriptedReads::default(),
        Kind::Context,
        &start,
        &red9c_vars(json!({"context_compact_handoff_result": {"compacted": false, "retry_guidance": "fixture retry"}})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "failed",
            "context_compact_guidance_message": "fixture retry",
            "context_compact_handoff_result": null,
        }))
    );
    assert_eq!(reads, Vec::new());

    // A delivery failure keeps its result (:124-125).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Context,
        &start,
        &red9c_vars(json!({"context_compact_handoff_result": {"delivery_failed": true, "retry_guidance": "fixture retry"}})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "failed",
            "context_compact_guidance_message": "fixture retry",
        }))
    );

    // A pending handoff resets the epoch (:116-118, :347-354).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Context,
        &start,
        &red9c_vars(json!({"context_compact_handoff_result": {"compacted": true}})),
    )
    .await;
    assert_eq!(result, changed(reset.clone()));

    // An unhosted terminal also resets a pending epoch, then writes the none band (:100-106).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Context,
        &start,
        &red9c_vars(json!({
            "native_terminal_hosted": false,
            "context_compact_handoff_result": {"compacted": true},
        })),
    )
    .await;
    assert_eq!(result, changed(reset));
}

// Red 9c. Turn-start context bands and thresholds (workflows/observer_context_usage.py:83-161,
// 389-423, 489-521).
#[tokio::test]
async fn turn_start_context_bands_match_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ReadCall, ScriptedReads, SessionRow, changed, event, observe};

    let start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    let usage = |used: i64, window: Option<i64>| ScriptedReads {
        session: Read::Available(SessionRow {
            context_used_tokens: Some(used),
            context_window: window,
            ..Default::default()
        }),
        ..Default::default()
    };
    let banded = |band: &str, block: &str, message: String| {
        changed(json!({
            "_context_usage_turn_seq": 1,
            "turns_since_compact": 1,
            "context_compact_mid_turn_pressure_band": band,
            "context_compact_block_message": block,
            "context_compact_guidance_kind": band,
            "context_compact_guidance_message": message,
        }))
    };
    let none = Map::new();

    // Block writes the block message twice (:155-161, :432-437).
    let block = red9c_block("260k", "200k", "225k");
    let (result, _) = observe(usage(260_000, None), Kind::Context, &start, &none).await;
    assert_eq!(result, banded("block", &block, block.clone()));

    // An unavailable handoff downgrades block to warn (:153-154).
    let (result, _) = observe(
        usage(300_000, None),
        Kind::Context,
        &start,
        &red9c_vars(json!({"context_compact_handoff_unavailable": true})),
    )
    .await;
    assert_eq!(
        result,
        banded("warn", "", red9c_warn("300k", "200k", "225k"))
    );

    // Python round() is half to even: 202.5 rounds to 202 (:520-521).
    let (result, _) = observe(usage(202_500, None), Kind::Context, &start, &none).await;
    assert_eq!(
        result,
        banded("warn", "", red9c_warn("202k", "200k", "225k"))
    );

    // A small window scales by the 0.50/0.75 ratios (:407-414).
    let (result, _) = observe(usage(60_000, Some(100_000)), Kind::Context, &start, &none).await;
    assert_eq!(result, banded("warn", "", red9c_warn("60k", "50k", "75k")));

    // An extended window uses the extended thresholds (:415-422).
    let (result, _) = observe(
        usage(260_000, Some(1_000_000)),
        Kind::Context,
        &start,
        &none,
    )
    .await;
    assert_eq!(
        result,
        banded("warn", "", red9c_warn("260k", "250k", "300k"))
    );

    // Usage unknown for 10 turns announces once (:138-148).
    let (result, reads) = observe(
        ScriptedReads::default(),
        Kind::Context,
        &start,
        &red9c_vars(json!({"turns_since_compact": 9})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "_context_usage_turn_seq": 1,
            "turns_since_compact": 10,
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
            "context_compact_guidance_kind": "unknown",
            "context_compact_guidance_message": "Context usage has been unknown for 10 non-plan turns. Call `gobby-sessions:set_handoff` with `clear_session=false` and a concise structured handoff at the next clean boundary.",
            "context_compact_unknown_announced": true,
        }))
    );
    assert_eq!(reads, vec![ReadCall::Session]);

    // Plan mode skips the read and writes the none band (:107, :129-131).
    let (result, reads) = observe(
        usage(300_000, None),
        Kind::Context,
        &start,
        &red9c_vars(json!({"plan_mode": true})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
        }))
    );
    assert_eq!(reads, Vec::new());
}

// Red 9c. After-tool context pressure (workflows/observer_context_usage.py:164-241).
#[tokio::test]
async fn mid_turn_context_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ReadCall, ScriptedReads, SessionRow, changed, event, observe};

    let tool = event(HookEventType::AfterTool, SessionSource::Claude, json!({}));
    let usage = |used: i64| ScriptedReads {
        session: Read::Available(SessionRow {
            context_used_tokens: Some(used),
            ..Default::default()
        }),
        ..Default::default()
    };
    let warn = red9c_warn("210k", "200k", "225k");
    let blank = json!({
        "context_compact_guidance_kind": "",
        "context_compact_guidance_message": "",
    });

    // A failed session read keeps the blank guidance assigned before it (:174-175, :196-199).
    let (result, reads) = observe(
        ScriptedReads {
            session: Read::Unavailable,
            ..Default::default()
        },
        Kind::Context,
        &tool,
        &Map::new(),
    )
    .await;
    assert_eq!(result, changed(blank.clone()));
    assert_eq!(reads, vec![ReadCall::Session]);

    // A rising band announces and resets the counter (:226-241).
    let (result, _) = observe(usage(210_000), Kind::Context, &tool, &Map::new()).await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "warn",
            "context_compact_guidance_message": warn.clone(),
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 0,
        }))
    );

    // A held band below the cadence only counts (:231-236).
    let (result, _) = observe(
        usage(210_000),
        Kind::Context,
        &tool,
        &red9c_vars(json!({
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_tool_calls_since_nudge": 1,
        })),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 2,
        }))
    );

    // The fifth call announces at the default cadence (:29, :234).
    let (result, _) = observe(
        usage(210_000),
        Kind::Context,
        &tool,
        &red9c_vars(json!({
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_tool_calls_since_nudge": 4,
        })),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "warn",
            "context_compact_guidance_message": warn,
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 0,
        }))
    );

    // Block always announces (:234).
    let block = red9c_block("300k", "200k", "225k");
    let (result, _) = observe(
        usage(300_000),
        Kind::Context,
        &tool,
        &red9c_vars(json!({"context_compact_mid_turn_pressure_band": "block"})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "block",
            "context_compact_guidance_message": block.clone(),
            "context_compact_mid_turn_pressure_band": "block",
            "context_compact_block_message": block,
            "context_compact_tool_calls_since_nudge": 0,
        }))
    );

    // Below warn resets the counter (:227-229).
    let (result, _) = observe(
        usage(1_000),
        Kind::Context,
        &tool,
        &red9c_vars(json!({"context_compact_tool_calls_since_nudge": 3})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 0,
        }))
    );

    // Plan mode and a compaction hold write the none band without a read (:187-194).
    let mut held = event(HookEventType::AfterTool, SessionSource::Claude, json!({}));
    held.metadata
        .insert("_compaction_hold_open".into(), json!(true));
    for (hook, vars) in [(&tool, json!({"mode_level": 0})), (&held, json!({}))] {
        let (result, reads) = observe(usage(300_000), Kind::Context, hook, &red9c_vars(vars)).await;
        assert_eq!(
            result,
            changed(json!({
                "context_compact_guidance_kind": "",
                "context_compact_guidance_message": "",
                "context_compact_mid_turn_pressure_band": "none",
                "context_compact_block_message": "",
                "context_compact_tool_calls_since_nudge": 0,
            }))
        );
        assert_eq!(reads, Vec::new());
    }

    // An unhosted terminal writes the none band (:179-181).
    let (result, reads) = observe(
        usage(300_000),
        Kind::Context,
        &tool,
        &red9c_vars(json!({"native_terminal_hosted": false})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
        }))
    );
    assert_eq!(reads, Vec::new());

    // A stale pending reset is cleared (:187-190, :200-201, :471-478).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Context,
        &tool,
        &red9c_vars(json!({"pending_context_reset": true, "turns_since_compact": 1})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "pending_context_reset": false,
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
        }))
    );
}

// Red 9c. Turn-start plan mode from the prompt and its precedence
// (workflows/observer_plan_mode.py:64-145, 224-273, 320-470).
#[tokio::test]
async fn plan_prompt_markers_match_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ReadCall, ScriptedReads, SessionRow, changed, event, observe};

    let prompt = |text: &str| {
        event(
            HookEventType::BeforeAgent,
            SessionSource::Claude,
            json!({"prompt": text}),
        )
    };
    let none = Map::new();
    let plan = json!({"plan_memory_write_nudge_fired": false, "plan_mode": true, "mode_level": 0});
    let bypass = json!({"chat_mode": "bypass", "mode_level": 2});
    let normal = json!({"chat_mode": "normal", "mode_level": 1});

    // A plan indicator in a system reminder; plan is not persisted to chat_mode (:354-361).
    let (result, reads) = observe(
        ScriptedReads::default(),
        Kind::Plan,
        &prompt("<system-reminder>Plan mode is active</system-reminder>"),
        &none,
    )
    .await;
    assert_eq!(result, changed(plan.clone()));
    assert_eq!(reads, vec![ReadCall::Session]);

    // Conversation history is removed case-insensitively before any marker (:44-47, :329).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Plan,
        &prompt(
            "<CONVERSATION-HISTORY id=\"x\"><system-reminder>Plan mode is active</system-reminder></conversation-history >\n<chat-mode status=\"act\">",
        ),
        &none,
    )
    .await;
    assert_eq!(result, changed(normal.clone()));

    // Each marker family in its order (:363-461).
    for (text, expected) in [
        (
            "<system-reminder>YOLO mode is active</system-reminder>",
            bypass.clone(),
        ),
        (
            "<system-reminder>Permission mode is default</system-reminder>",
            normal.clone(),
        ),
        (
            "<system-reminder>Exited Plan Mode</system-reminder>",
            bypass.clone(),
        ),
        ("# Active Approval Mode: Plan", plan.clone()),
        ("# Active Approval Mode: Execute", bypass.clone()),
        ("<plan-mode status=\"active\">", plan.clone()),
        ("<plan-mode status=\"approved\">", bypass.clone()),
        ("<PLAN-MODE\tdraft>", plan.clone()),
        ("<chat-mode status=\"yolo\">", bypass.clone()),
        ("<chat-mode status=\"auto\">", bypass.clone()),
        ("<chat-mode status=\"act\">", normal.clone()),
    ] {
        let (result, _) = observe(ScriptedReads::default(), Kind::Plan, &prompt(text), &none).await;
        assert_eq!(result, changed(expected), "{text}");
    }

    // Workflow variables apply, then the markers apply over them (:129-145): chat_mode is
    // written by the first and kept in the write-set.
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Plan,
        &prompt("<system-reminder>Plan mode is active</system-reminder>"),
        &red9c_vars(json!({"chat_mode": "normal"})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "chat_mode": "normal",
            "mode_level": 0,
            "plan_memory_write_nudge_fired": false,
            "plan_mode": true,
        }))
    );

    // A structured chat_mode wins and is normalized (:93-104, :201-205).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Plan,
        &event(
            HookEventType::BeforeAgent,
            SessionSource::Claude,
            json!({"chat_mode": "Accept-Edits", "prompt": "<plan-mode status=\"active\">"}),
        ),
        &none,
    )
    .await;
    assert_eq!(result, changed(normal));

    // A web-chat session persists its stored mode, plan included (:77-91).
    let (result, _) = observe(
        ScriptedReads {
            session: Read::Available(SessionRow {
                session_type: "web_chat".into(),
                chat_mode: Some("plan".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        Kind::Plan,
        &prompt("<chat-mode status=\"act\">"),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "plan_memory_write_nudge_fired": false,
            "plan_mode": true,
            "chat_mode": "plan",
            "mode_level": 0,
        }))
    );

    // Born-passing: Codex tool events leave the mode to the transcript (:169-170).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Plan,
        &event(
            HookEventType::BeforeTool,
            SessionSource::Codex,
            json!({"permission_mode": "plan"}),
        ),
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
}

// Red 9c. Git commit recognition through the commit observer, with no working directory
// (workflows/observer_commits.py:49-96, 145-186; workflows/git_commit_parsing.py:52-188).
#[tokio::test]
async fn commit_recognition_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe};

    let shell = |command: &str, output: &str| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"tool_name": "Bash", "tool_input": {"command": command}, "tool_output": output}),
        )
    };
    let committed = changed(json!({"task_has_commits": true, "_found_work_fix_commit_turn": true}));
    let none = Map::new();
    let line = "[main abc1234] fixture\n 1 file changed";

    // Commands the parser reports, each with commit output (:157-175).
    for command in [
        "git commit -m fixture",
        "cd fixture && git commit -am fixture",
        "git -C fixture commit -m fixture",
        "git -c user.name=fixture commit -m fixture",
        "/usr/bin/git --no-pager commit -m fixture",
        "FIXTURE=1 git commit -m fixture",
        "bash -c 'git commit -m fixture'",
        "echo $(git commit -m fixture)",
        "echo git commit",
        // Unscannable: the quote-stripped fallback finds a git word (git_commit_parsing.py:70-84).
        "git commit -m 'unterminated",
    ] {
        let (result, reads) = observe(
            ScriptedReads::default(),
            Kind::Commit,
            &shell(command, line),
            &none,
        )
        .await;
        assert_eq!(result, committed, "{command}");
        assert_eq!(reads, Vec::new());
    }

    // A provider success with plain output is the fallback credit (:177-185).
    let mut succeeded = shell("git commit -m fixture", " 1 file changed");
    succeeded.metadata.insert("is_failure".into(), json!(false));
    let (result, _) = observe(ScriptedReads::default(), Kind::Commit, &succeeded, &none).await;
    assert_eq!(result, committed);

    // close_task with a commit sha and a closed result links the commit (:49-96;
    // observer_utils.py:15-28).
    let close = |output: serde_json::Value, input: serde_json::Value| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"mcp_server": "gobby-tasks", "mcp_tool": "close_task", "tool_input": input, "tool_output": output}),
        )
    };
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Commit,
        &close(
            json!({"result": {"closed": true}}),
            json!({"arguments": {"commit_sha": "abc1234"}}),
        ),
        &none,
    )
    .await;
    assert_eq!(result, committed);

    // A truthy non-mapping tool_input raises inside detect_commit_link (:67-68), an observer
    // failure (observer_dispatch.py:78-89).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Commit,
        &close(json!({"result": {"closed": true}}), json!("fixture text")),
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Failed);

    // Born-passing: commands the parser does not report (git_commit_parsing.py:147-188).
    for command in [
        "git status",
        "git log --grep commit",
        "gitk commit",
        "git -C commit status",
        "# git commit -m fixture",
        "cd fixture",
        "echo 'unterminated",
    ] {
        let (result, _) = observe(
            ScriptedReads::default(),
            Kind::Commit,
            &shell(command, line),
            &none,
        )
        .await;
        assert_eq!(result, ObserverResult::Unchanged, "{command}");
    }

    // Born-passing: a provider failure (:151-153), a no-op commit under success (:44-45), and
    // close_task without a closed result (:79).
    let mut failed = shell("git commit -m fixture", line);
    failed.metadata.insert("is_failure".into(), json!(true));
    let mut nothing = shell("git commit -m fixture", "nothing added to commit");
    nothing.metadata.insert("is_failure".into(), json!(false));
    let open = close(
        json!({"result": {}}),
        json!({"arguments": {"commit_sha": "abc1234"}}),
    );
    for hook in [&failed, &nothing, &open] {
        let (result, _) = observe(ScriptedReads::default(), Kind::Commit, hook, &none).await;
        assert_eq!(result, ObserverResult::Unchanged);
    }
}

// Red 9c; red 9d pop ruling 09c34504 (reverses O2). The terminal observer's leading pop
// (workflows/observer_terminal_hosting.py:10) emits nothing: Python never persists a top-level
// pop (workflows/hooks.py:838-852), so the stored value survives the early returns.
#[tokio::test]
async fn terminal_pop_emits_nothing_on_early_returns() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ScriptedReads, SessionRow, event, observe};

    let start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    let held = red9c_vars(json!({"native_terminal_hosted": true}));
    let web_chat = || {
        Read::Available(SessionRow {
            session_type: "web_chat".into(),
            ..Default::default()
        })
    };

    // A held key and a non-terminal session: the pop emits nothing (:10, :16-17).
    let (result, _) = observe(
        ScriptedReads {
            session: web_chat(),
            ..Default::default()
        },
        Kind::Terminal,
        &start,
        &held,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);

    // A held key with no session row: the pop emits nothing (:16-17).
    let (result, _) = observe(ScriptedReads::default(), Kind::Terminal, &start, &held).await;
    assert_eq!(result, ObserverResult::Unchanged);

    // A failed session read is the observer's failure (:16; observer_dispatch.py:78-89).
    let (result, _) = observe(
        ScriptedReads {
            session: Read::Unavailable,
            ..Default::default()
        },
        Kind::Terminal,
        &start,
        &held,
    )
    .await;
    assert_eq!(result, ObserverResult::Failed);

    // Born-passing: an absent key and no session row write nothing.
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Terminal,
        &start,
        &Map::new(),
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
}
// Red 9c, ruling S2. Observers read by the verified driver session id, never by the event's raw
// `metadata._platform_session_id` (Python reads by the latter: workflows/hooks.py:302). Without
// a driver id they read nothing and write nothing.

// Red 9c (S2). The id every read asks for is the driver id passed in.
#[tokio::test]
async fn observer_reads_ask_the_verified_session_id() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ReadCall, ScriptedReads, SessionRow, changed, event, observe_as};
    use uuid::Uuid;

    let verified = Uuid::from_u128(777);
    let raw = Uuid::from_u128(999);
    let mut start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    start
        .metadata
        .insert("_platform_session_id".into(), json!(raw.to_string()));

    // Terminal hosting reads the session row, then the live target
    // (workflows/observer_terminal_hosting.py:16-20).
    let (result, reads, asked) = observe_as(
        ScriptedReads {
            session: Read::Available(SessionRow {
                session_type: "terminal".into(),
                ..Default::default()
            }),
            terminal_live: Read::Available(true),
            ..Default::default()
        },
        Kind::Terminal,
        &start,
        &Map::new(),
        Some(verified),
    )
    .await;
    assert_eq!(result, changed(json!({"native_terminal_hosted": true})));
    assert_eq!(asked, vec![verified, verified]);
    assert!(!asked.contains(&raw));
    assert_eq!(reads, vec![ReadCall::Session, ReadCall::TerminalLive]);

    // Context usage reads the session row (workflows/observer_context_usage.py:109-110, 357-364).
    let (result, _, asked) = observe_as(
        ScriptedReads {
            session: Read::Available(SessionRow {
                context_used_tokens: Some(210_000),
                ..Default::default()
            }),
            ..Default::default()
        },
        Kind::Context,
        &start,
        &Map::new(),
        Some(verified),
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
            "context_compact_guidance_message": red9c_warn("210k", "200k", "225k"),
        }))
    );
    assert_eq!(asked, vec![verified]);

    // Plan resolution loads the session first (workflows/observer_plan_mode.py:71).
    let (_, _, asked) = observe_as(
        ScriptedReads::default(),
        Kind::Plan,
        &start,
        &Map::new(),
        Some(verified),
    )
    .await;
    assert_eq!(asked, vec![verified]);
}

// Red 9c (S2). BORN-PASSING: without a driver id no observer reads or writes, so every kind
// is `Unchanged` with no read and no id asked, whatever the event and reads would give.
#[tokio::test]
async fn observers_without_a_driver_session_read_nothing() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ScriptedReads, SessionRow, event, observe_as};

    let scripted = || ScriptedReads {
        session: Read::Available(SessionRow {
            session_type: "terminal".into(),
            context_used_tokens: Some(300_000),
            transcript_path: Some("fixture/rollout.jsonl".into()),
            ..Default::default()
        }),
        terminal_live: Read::Available(true),
        transcript: Read::Available(
            "{\"type\":\"user\",\"message\":{\"content\":\"[Request interrupted by user]\"}}\n"
                .into(),
        ),
        ..Default::default()
    };
    let cases = [
        (
            Kind::Terminal,
            event(HookEventType::BeforeAgent, SessionSource::Claude, json!({})),
        ),
        (
            Kind::Context,
            event(HookEventType::BeforeAgent, SessionSource::Claude, json!({})),
        ),
        (
            Kind::Plan,
            event(
                HookEventType::BeforeTool,
                SessionSource::Claude,
                json!({"permission_mode": "plan"}),
            ),
        ),
        (
            Kind::Interrupt,
            event(
                HookEventType::Stop,
                SessionSource::Claude,
                json!({"transcript_path": "fixture/claude.jsonl"}),
            ),
        ),
        (
            Kind::Commit,
            event(
                HookEventType::AfterTool,
                SessionSource::Claude,
                json!({"tool_name": "Bash", "tool_input": {"command": "git commit -m fixture"}, "tool_output": "[main abc1234] fixture"}),
            ),
        ),
        (
            Kind::Mcp,
            event(
                HookEventType::AfterTool,
                SessionSource::Claude,
                json!({"mcp_server": "fixture-server", "mcp_tool": "fixture-tool", "tool_output": {"result": {"ok": true}}}),
            ),
        ),
    ];
    let held = red9c_vars(json!({"native_terminal_hosted": true}));
    for (kind, hook) in &cases {
        let (result, reads, asked) = observe_as(scripted(), *kind, hook, &held, None).await;
        assert_eq!(result, ObserverResult::Unchanged, "{kind:?}");
        assert_eq!(reads, Vec::new(), "{kind:?}");
        assert_eq!(asked, Vec::<uuid::Uuid>::new(), "{kind:?}");
    }
}

// Red 9c (S2). The staged-delivery handoff record (workflows/observer_context_usage.py:268-290)
// binds to the verified driver id. DIFFERENCE: Python compares the payload's session with
// `event.metadata.get("_platform_session_id")` (:274); under ruling S2 the raw metadata id
// never binds.
#[tokio::test]
async fn staged_handoff_binds_the_verified_session() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ReadCall, ScriptedReads, changed, event, observe_as};
    use uuid::Uuid;

    let verified = Uuid::from_u128(777);
    let raw = Uuid::from_u128(999);
    let staged = |payload_session: Uuid| {
        let mut hook = event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({
                "mcp_server": "gobby-sessions",
                "mcp_tool": "set_handoff",
                "tool_input": {},
                "tool_output": {"success": true, "result": {
                    "handoff_staged": true,
                    "delivery_pending": true,
                    "attempt_id": "fixture-attempt",
                    "session_id": payload_session.to_string(),
                    "clear_session": false,
                }},
            }),
        );
        // A provider success (workflows/observer_utils.py:76-89), and an unverified raw id.
        hook.metadata.insert("is_failure".into(), json!(false));
        hook.metadata
            .insert("_platform_session_id".into(), json!(raw.to_string()));
        hook
    };

    // The payload names the verified session: the staged record is written (:268-290), and its
    // pending delivery gates the band to none with no session read (:191-194, :316-321).
    let (result, reads, asked) = observe_as(
        ScriptedReads::default(),
        Kind::Context,
        &staged(verified),
        &Map::new(),
        Some(verified),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_handoff_result": {
                "handoff_staged": true,
                "delivery_pending": true,
                "attempt_id": "fixture-attempt",
                "clear_session": false,
            },
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 0,
        }))
    );
    assert_eq!(reads, Vec::new());
    assert_eq!(asked, Vec::<Uuid>::new());

    // The payload names only the raw metadata id: no record (Python would record it, :274).
    // The band then reads the verified session and finds no usage (:196-205).
    let (result, reads, asked) = observe_as(
        ScriptedReads::default(),
        Kind::Context,
        &staged(raw),
        &Map::new(),
        Some(verified),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
        }))
    );
    assert_eq!(reads, vec![ReadCall::Session]);
    assert_eq!(asked, vec![verified]);

    // A delivery failure already held for the same attempt keeps it (:277-283); the failed
    // gate then reads the session and finds no usage.
    let (result, _, _) = observe_as(
        ScriptedReads::default(),
        Kind::Context,
        &staged(verified),
        &red9c_vars(json!({"context_compact_handoff_result": {
            "delivery_failed": true,
            "attempt_id": "fixture-attempt",
        }})),
        Some(verified),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
        }))
    );
}

// Red 9d (ruling 1b0ed9c1). The lifecycle reports every write it makes, equal values included;
// the driver filters against its loaded snapshot afterwards (green 12). These helpers are the
// reset write-sets, plus `extra`.
fn red9d_merge(
    base: serde_json::Value,
    extra: serde_json::Value,
) -> Map<String, serde_json::Value> {
    let mut merged = red9c_vars(base);
    merged.extend(red9c_vars(extra));
    merged
}

/// The survey flag, the turn-start reset and initial discovery when no blocked turn end is
/// pending and servers are not yet listed (core.py:329 and :458-479;
/// blocked_tool_recovery.py:208-214; block_batching.py:126-128).
fn red9d_turn_start(extra: serde_json::Value) -> Map<String, serde_json::Value> {
    red9d_merge(
        json!({
            "consecutive_tool_blocks": 0,
            "_last_blocked_tool": "",
            "_last_blocked_rule_name": "",
            "_last_blocked_reason": "",
            "_last_blocked_recovery_conditions": [],
            "_last_blocked_batch_counted": false,
            "tool_block_pending": false,
            "stop_attempts": 0,
            "_block_reasons_shown": [],
            "_gobby_feedback_survey_active": false,
        }),
        extra,
    )
}

/// The after-tool success reset of one block scope (evaluation.py:284-287).
fn red9d_after_tool_reset(extra: serde_json::Value) -> Map<String, serde_json::Value> {
    red9d_merge(
        json!({
            "tool_block_pending": false,
            "_last_blocked_tool": "",
            "_last_blocked_rule_name": "",
            "_last_blocked_reason": "",
            "_last_blocked_recovery_conditions": [],
            "_last_blocked_batch_counted": false,
            "consecutive_tool_blocks": 0,
        }),
        extra,
    )
}

// Red 9d. The turn-start write-set is reported whole, whatever the snapshot holds; the reset
// stays flat for a subagent context (core.py:458-479).
#[tokio::test]
async fn turn_start_write_set_is_reported_whole() {
    use gobby_workflows::event::SessionSource;
    use lifecycle_rewrite::{Seams, subject as seams_subject};
    use observer_reads::event;

    let lifecycle = seams_subject(Seams::default());
    let start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));

    // An empty snapshot reports the resets without marking discovery complete.
    let mut pass = ScriptedPass::default();
    let fresh = run_case(&lifecycle, &start, &Map::new(), &mut pass)
        .await
        .expect("completed fixture turn start");
    assert_eq!(fresh.eager_changes, red9d_turn_start(json!({})));

    // Without a completed inventory, the next turn requests discovery again.
    let settled = red9d_turn_start(json!({}));
    let mut pass = ScriptedPass::default();
    let again = run_case(&lifecycle, &start, &settled, &mut pass)
        .await
        .expect("completed fixture turn start");
    assert_eq!(again.eager_changes, red9d_turn_start(json!({})));
    assert_eq!(
        again.response.metadata["mcp_calls"],
        fresh.response.metadata["mcp_calls"]
    );

    // A blocked turn end keeps its attempts and shown reasons, and listed servers are not
    // listed again: those attempt counters are left alone. The top-level pop of
    // `_blocked_turn_end_pending` (core.py:459) emits nothing (pop ruling 09c34504).
    let blocked = red9c_vars(json!({
        "_blocked_turn_end_pending": true,
        "stop_attempts": 3,
        "_block_reasons_shown": ["fixture"],
        "servers_listed": true,
    }));
    let mut pass = ScriptedPass::default();
    let held = run_case(&lifecycle, &start, &blocked, &mut pass)
        .await
        .expect("completed fixture turn start");
    let mut kept = red9d_turn_start(json!({}));
    for key in ["stop_attempts", "_block_reasons_shown"] {
        kept.remove(key);
    }
    assert_eq!(held.eager_changes, kept);
    assert_eq!(held.response.metadata.get("mcp_calls"), None);

    // A subagent context reports the same flat resets without a scope write.
    let scoped = red9c_vars(json!({
        "_last_blocked_scopes": {"fixture-agent": {
            "consecutive_tool_blocks": 2,
            "tool_block_pending": true,
        }},
    }));
    let agent_start = event(
        HookEventType::BeforeAgent,
        SessionSource::Claude,
        json!({"agent_id": "fixture-agent"}),
    );
    let mut pass = ScriptedPass::default();
    let own = run_case(&lifecycle, &agent_start, &scoped, &mut pass)
        .await
        .expect("completed fixture subagent turn start");
    assert_eq!(own.eager_changes, red9d_turn_start(json!({})));
}

// Red 9d. The after-tool success reset is reported whole for the issuing context's block scope
// (evaluation.py:270-291; event_utils.py:186-190). Scoped, it is one whole
// `_last_blocked_scopes` value, the nested process-token pop included.
#[tokio::test]
async fn after_tool_success_reset_is_reported_whole() {
    use gobby_workflows::event::SessionSource;
    use lifecycle_rewrite::{Seams, subject as seams_subject};
    use observer_reads::event;

    let lifecycle = seams_subject(Seams::default());
    let succeeded = |data: serde_json::Value| {
        let mut hook = event(HookEventType::AfterTool, SessionSource::Claude, data);
        hook.metadata = red9c_vars(json!({"is_failure": false}));
        hook
    };
    let read = json!({"tool_name": "Read", "tool_output": "fixture"});
    let write = json!({"tool_name": "Write", "canonical_tool_kind": "write", "tool_output": "ok"});

    // Every event with a trigger also writes the survey flag, always flat (core.py:329).
    let flagged = |mut writes: Map<String, serde_json::Value>| {
        writes.insert("_gobby_feedback_survey_active".into(), json!(false));
        writes
    };

    // Flat, on an empty snapshot: the seven reset writes.
    let mut pass = ScriptedPass::default();
    let fresh = run_case(&lifecycle, &succeeded(read.clone()), &Map::new(), &mut pass)
        .await
        .expect("completed fixture success");
    assert_eq!(
        fresh.eager_changes,
        flagged(red9d_after_tool_reset(json!({})))
    );

    // Flat, already reset: still the seven writes.
    let reset = red9d_after_tool_reset(json!({}));
    let mut pass = ScriptedPass::default();
    let again = run_case(&lifecycle, &succeeded(read.clone()), &reset, &mut pass)
        .await
        .expect("completed fixture success");
    assert_eq!(again.eager_changes, flagged(reset.clone()));

    // Flat, a successful write also settles the edit/write mark. The flat token pop
    // (event_utils.py:190) emits nothing (pop ruling 09c34504).
    let pending = red9c_vars(json!({
        "edit_write_pending": true,
        "edit_write_pending_process": "fixture-process-a",
        "edit_write_stop_blocks": 1,
    }));
    let settled = red9d_after_tool_reset(json!({
        "edit_write_pending": false,
        "edit_write_stop_blocks": 0,
    }));
    let mut pass = ScriptedPass::default();
    let written = run_case(&lifecycle, &succeeded(write.clone()), &pending, &mut pass)
        .await
        .expect("completed fixture write success");
    assert_eq!(written.eager_changes, flagged(settled.clone()));

    // Flat, a non-write success after a failure leaves the mark unwritten.
    let failed_turn = red9c_vars(json!({
        "tool_block_pending": true,
        "edit_write_pending": true,
        "edit_write_pending_process": "fixture-process-a",
    }));
    let mut pass = ScriptedPass::default();
    let kept = run_case(
        &lifecycle,
        &succeeded(read.clone()),
        &failed_turn,
        &mut pass,
    )
    .await
    .expect("completed fixture success");
    assert_eq!(
        kept.eager_changes.get("tool_block_pending"),
        Some(&json!(false))
    );
    assert_eq!(kept.eager_changes.get("edit_write_pending"), None);

    // Scoped write: one whole `_last_blocked_scopes` value; the flat variables are not written.
    let mut scoped_write = write;
    scoped_write["agent_id"] = json!("fixture-agent");
    let scoped = red9c_vars(json!({
        "_last_blocked_scopes": {"fixture-agent": {
            "edit_write_pending": true,
            "edit_write_pending_process": "fixture-process-a",
            "edit_write_stop_blocks": 1,
        }},
    }));
    let mut pass = ScriptedPass::default();
    let own = run_case(&lifecycle, &succeeded(scoped_write), &scoped, &mut pass)
        .await
        .expect("completed fixture subagent write success");
    assert_eq!(
        own.eager_changes,
        flagged(red9c_vars(
            json!({"_last_blocked_scopes": {"fixture-agent": settled}})
        ))
    );

    // Scoped, already reset: still one whole `_last_blocked_scopes` write.
    let mut scoped_read = read;
    scoped_read["agent_id"] = json!("fixture-agent");
    let scoped_reset = red9c_vars(json!({"_last_blocked_scopes": {"fixture-agent": reset}}));
    let mut pass = ScriptedPass::default();
    let own_again = run_case(
        &lifecycle,
        &succeeded(scoped_read),
        &scoped_reset,
        &mut pass,
    )
    .await
    .expect("completed fixture subagent success");
    assert_eq!(own_again.eager_changes, flagged(scoped_reset));
}

// Red 9d (ruling 98321e8a, option A). Dispatching the terminal kind removes
// `native_terminal_hosted` from the view, and only the view, before that observer runs
// (observer_terminal_hosting.py:10; observer_dispatch.py:91-99). Later observers and the pass
// see it absent unless the observer wrote it, whatever the observer returns; eager_changes
// does not carry the removal. An event that does not dispatch the terminal kind leaves the
// view untouched.
#[tokio::test]
async fn terminal_dispatch_removes_hosting_from_the_view_only() {
    const HOSTED: &str = "native_terminal_hosted";
    let stored_false = Map::from_iter([(HOSTED.into(), json!(false))]);
    let cases = [
        // (terminal result, event, view after the terminal kind, eager_changes value)
        (
            ObserverResult::Unchanged,
            HookEventType::BeforeAgent,
            None,
            None,
        ),
        (
            ObserverResult::Failed,
            HookEventType::BeforeAgent,
            None,
            None,
        ),
        (
            note(HOSTED, json!(true)),
            HookEventType::BeforeAgent,
            Some(json!(true)),
            Some(json!(true)),
        ),
        (
            ObserverResult::Unchanged,
            HookEventType::AfterTool,
            Some(json!(false)),
            None,
        ),
    ];
    for (terminal, kind, view, written) in cases {
        let observers = Arc::new(ScriptedObservers::new([(Kind::Terminal, terminal)]));
        let lifecycle = subject(observers.clone());
        let mut pass = ScriptedPass::default();
        let outcome = run_case(&lifecycle, &hook(kind), &stored_false, &mut pass)
            .await
            .expect("completed fixture hosting case");
        let context = observers
            .reads()
            .into_iter()
            .find(|read| read.kind == Kind::Context)
            .map(|read| read.variables.get(HOSTED).cloned());
        assert_eq!(context, Some(view.clone()), "{kind:?}");
        let passed = pass
            .reads
            .first()
            .map(|read| read.variables.get(HOSTED).cloned());
        assert_eq!(passed, Some(view), "{kind:?}");
        assert_eq!(
            outcome.eager_changes.get(HOSTED).cloned(),
            written,
            "{kind:?}"
        );
    }
}

// Red 9e. The authored-merge read is owed (plan-drift D3). With a working directory and a lone
// command the closed grammar names (workflows/git_lone_command.py:14-27), Python reads HEAD and
// HEAD^2 (workflows/observer_commits.py:99-142). Native writes the commit credit (:170-174) and
// never `_authored_merge_commits`; Python writes the same when that HEAD read yields nothing.
#[tokio::test]
async fn owed_merge_read_writes_only_the_commit_credit() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe};

    let shell = |command: &str, output: &str| {
        let mut call = event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"tool_name": "Bash", "tool_input": {"command": command}, "tool_output": output}),
        );
        call.cwd = Some("fixture/repo".into());
        call
    };
    let none = Map::new();

    // A credited lone commit (:170-174, :115-125): the credit only.
    let (result, reads) = observe(
        ScriptedReads::default(),
        Kind::Commit,
        &shell(
            "git commit -m 'fixture'",
            "[main abc1234] fixture\n 1 file changed",
        ),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({"task_has_commits": true, "_found_work_fix_commit_turn": true}))
    );
    assert!(reads.is_empty());

    // A clean lone merge is the owed read itself (:128-142, :157-159): nothing is written.
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Commit,
        &shell(
            "git merge --no-ff fixture-branch",
            "Merge made by the 'ort' strategy.\n",
        ),
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
}

#[tokio::test]
async fn driver_observes_merge_history_on_the_admitted_node() {
    use driver_cases::{Admission, Probe, input};
    use gobby_core::hook_ledger::EpochScope;
    use gobby_workflows::engine::driver::{DriverInput, RuleDriver};
    use gobby_workflows::engine::tool_class::ToolClassPolicy;
    use gobby_workflows::event::SessionSource;
    use gobby_workflows::seams::{
        NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
    };
    use lifecycle_rewrite::Seams;
    use observer_reads::{ScriptedReads, event, observers};
    use std::sync::Mutex;
    use uuid::Uuid;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SECOND_PARENT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const CWD: &str = "/synthetic/node/checkout";
    const REPO: &str = "/synthetic/node/checkout/side";
    const HISTORY: &str = "_authored_merge_commits";
    const MACHINE: Uuid = Uuid::from_u128(505);

    struct MergeCheckout {
        reads: Arc<Mutex<Vec<String>>>,
        parent_available: bool,
    }

    impl NodeCheckoutBackend for MergeCheckout {
        fn read(
            &mut self,
            machine_id: Uuid,
            request: NodeRequest,
        ) -> Result<NodeReply, NodeReadError> {
            assert_eq!(machine_id, MACHINE);
            let NodeRequest::Git {
                cwd,
                args,
                stdin,
                timeout_ms,
            } = request
            else {
                panic!("expected a bounded revision read, got {request:?}");
            };
            assert_eq!(cwd, REPO);
            assert!(stdin.is_none());
            assert!((1..=5_000).contains(&timeout_ms));
            let [verb, verify, quiet, revision] = args.as_slice() else {
                panic!("expected git rev-parse with a single revision, got {args:?}");
            };
            assert_eq!(verb, "rev-parse");
            assert_eq!(verify, "--verify");
            assert!(quiet == "-q" || quiet == "--quiet");
            let revision = revision.to_str().expect("fixture revision");
            let mut reads = self.reads.lock().expect("revision reads");
            let sha = match reads.as_slice() {
                [] => {
                    assert_eq!(revision, "HEAD^{commit}");
                    HEAD
                }
                [_] => {
                    assert_eq!(revision, format!("{HEAD}^2"));
                    SECOND_PARENT
                }
                _ => panic!("unexpected extra revision read {revision}"),
            };
            reads.push(revision.to_owned());
            if sha == SECOND_PARENT && !self.parent_available {
                return Err(NodeReadError::TransportClosed);
            }
            Ok(NodeReply::Git(NodeGitResult {
                exit_code: Some(0),
                timed_out: false,
                stdout: format!("{sha}\n").into_bytes(),
                stderr: String::new(),
                truncated: false,
            }))
        }
    }

    let history: Vec<_> = (0..50).map(|n| json!(format!("{n:040x}"))).collect();
    let mut stored = history.clone();
    stored.extend([history[10].clone(), json!(false)]);
    let mut bounded = history[1..].to_vec();
    bounded.push(json!(HEAD));

    for (command, output, parent_available, committed, expected, expected_reads) in [
        (
            "git -C side merge --no-ff fixture",
            "Merge made by the 'ort' strategy.\n",
            true,
            false,
            &bounded,
            2,
        ),
        (
            "git -C side commit --no-edit",
            "[fixture abc1234] fixture\n",
            false,
            true,
            &stored,
            2,
        ),
        (
            "git -C side merge --continue",
            "[fixture abc1234] fixture\n",
            true,
            false,
            &bounded,
            2,
        ),
        (
            "git -C side merge --no-ff fixture && echo credited",
            "Merge made by the 'ort' strategy.\n",
            true,
            false,
            &stored,
            0,
        ),
        // Neither of these records a commit, whatever the output says.
        (
            "git -C side merge --abort",
            "[fixture abc1234] fixture\n",
            true,
            false,
            &stored,
            0,
        ),
        (
            "git -C side add -- shared.txt",
            "[fixture abc1234] fixture\n",
            true,
            false,
            &stored,
            0,
        ),
    ] {
        let probe = Arc::new(Probe::default());
        probe
            .persisted
            .lock()
            .expect("stored variables")
            .insert(HISTORY.into(), json!(stored));
        let lifecycle = lifecycle_rewrite::subject(Seams {
            observers: observers(Arc::new(ScriptedReads::default())),
            ..Seams::default()
        });
        let reads = Arc::new(Mutex::new(Vec::new()));
        let backend_reads = reads.clone();
        let driver = driver_cases::subject(Vec::new(), probe.clone(), Arc::new(lifecycle))
            .with_node_checkout(move || {
                crate::outside_worktree(
                    MergeCheckout {
                        reads: backend_reads.clone(),
                        parent_available,
                    },
                    crate::DirTest::Here,
                )
            });
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"tool_name": "Bash", "command": command, "tool_output": output}),
        );
        hook.cwd = Some(CWD.into());
        hook.machine_id = Some(Uuid::from_u128(506).to_string());
        let mut admission = Admission(0);
        let result = driver
            .evaluate(DriverInput {
                checkout_origin: EpochScope::Remote(MACHINE),
                ..input(
                    &mut hook,
                    Some(Uuid::from_u128(507)),
                    &classes,
                    &mut admission,
                )
            })
            .await
            .expect("passive observation completes");

        assert_eq!(result.response.decision, HookDecision::Allow, "{command}");
        assert_eq!(admission.0, 1, "{command}");
        let variables = probe.variables();
        assert_eq!(variables.get(HISTORY), Some(&json!(expected)), "{command}");
        assert_eq!(
            reads.lock().expect("revision reads").len(),
            expected_reads,
            "{command}"
        );
        assert_eq!(
            variables.get("task_has_commits"),
            committed.then_some(&json!(true)),
            "{command}"
        );
    }
}

/// The native pass does not produce deferred proxy hooks yet. Only that output is synthetic.
struct WithProxyHook<'a>(&'a mut dyn PassRunner);

impl PassRunner for WithProxyHook<'_> {
    fn refused(
        &mut self,
        rule_name: &'static str,
        data: &Map<String, serde_json::Value>,
        variables: &Map<String, serde_json::Value>,
    ) {
        self.0.refused(rule_name, data, variables);
    }

    fn evaluate<'a>(
        &'a mut self,
        triggers: &'a [RuleTriggerEvent],
        data: &'a Map<String, serde_json::Value>,
        variables: &'a Map<String, serde_json::Value>,
        facts: &'a Map<String, serde_json::Value>,
        mode: PassMode,
    ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
        Box::pin(async move {
            let mut result = self
                .0
                .evaluate(triggers, data, variables, facts, mode)
                .await?;
            if mode == PassMode::Full {
                result.proxy_hooks.push(lifecycle_rewrite::proxy_hook());
            }
            Ok(result)
        })
    }
}

struct ProxyFixture<L>(L);

impl<L: DriverLifecycle> DriverLifecycle for ProxyFixture<L> {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move { self.0.run(context, &mut WithProxyHook(pass)).await })
    }
}

#[tokio::test]
async fn driver_admits_only_the_original_conflicted_write() {
    use driver_cases::{Admission, Probe, input};
    use gobby_core::hook_ledger::EpochScope;
    use gobby_workflows::engine::driver::{DriverInput, PassProject, RuleDriver};
    use gobby_workflows::engine::tool_class::ToolClassPolicy;
    use gobby_workflows::event::SessionSource;
    use gobby_workflows::seams::{
        CheckoutFacts, NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
        PathFact, PathKind,
    };
    use lifecycle_rewrite::{
        EnforcementCall, ProxyResult, RecordingEnforcement, ScriptedProxy, Seams, object,
    };
    use observer_reads::event;
    use serde_json::Value;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use uuid::Uuid;

    const ROOT: &str = "/synthetic/node/task-checkout";
    /// The task's main checkout, on `fixture-integration`.
    const MAIN: &str = "/synthetic/node/main-checkout";
    const METADATA_NAME: &str = "original_tool_name";
    const INTEGRATION_TIP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MACHINE: Uuid = Uuid::from_u128(508);
    const SESSION: Uuid = Uuid::from_u128(509);
    const PROJECT: Uuid = Uuid::from_u128(510);

    struct WriteCheckout(Arc<AtomicUsize>);

    impl NodeCheckoutBackend for WriteCheckout {
        fn read(
            &mut self,
            machine_id: Uuid,
            request: NodeRequest,
        ) -> Result<NodeReply, NodeReadError> {
            assert_eq!(machine_id, MACHINE);
            match request {
                NodeRequest::Files {
                    paths, read_limit, ..
                } => {
                    assert!(read_limit.is_none());
                    let files = paths
                        .into_iter()
                        .map(|path| {
                            // The node expands a leading `~`.
                            let expanded = path.replacen("~/", "/synthetic/node/", 1);
                            let resolved = Path::new(ROOT)
                                .join(&expanded)
                                .to_string_lossy()
                                .into_owned();
                            assert!(resolved == ROOT || resolved.starts_with(&format!("{ROOT}/")));
                            PathFact {
                                kind: if resolved == ROOT {
                                    PathKind::Dir
                                } else {
                                    PathKind::File
                                },
                                path,
                                resolved,
                                checkout_root: Some(ROOT.into()),
                                git_common_dir: None,
                                project_root: Some(ROOT.into()),
                                project_id: Some(PROJECT.to_string()),
                                data: None,
                                truncated: false,
                            }
                        })
                        .collect();
                    Ok(NodeReply::Files(CheckoutFacts {
                        root: ROOT.into(),
                        project_id: PROJECT.to_string(),
                        home: "/synthetic/node".into(),
                        temp_dir: "/synthetic/tmp".into(),
                        files,
                    }))
                }
                NodeRequest::Git {
                    cwd,
                    args,
                    stdin,
                    timeout_ms,
                } => {
                    assert!(stdin.is_none());
                    assert!((1..=5_000).contains(&timeout_ms));
                    self.0.fetch_add(1, Ordering::SeqCst);
                    let args: Vec<_> = args
                        .iter()
                        .map(|arg| arg.to_str().expect("fixture revision"))
                        .collect();
                    let stdout = match (cwd.as_str(), args.as_slice()) {
                        (MAIN, ["rev-parse", "--path-format=absolute", "--git-common-dir"]) => {
                            format!("{MAIN}/.git\n").into_bytes()
                        }
                        (MAIN, ["symbolic-ref", "--quiet", "HEAD"]) => {
                            b"refs/heads/fixture-integration\n".to_vec()
                        }
                        (
                            ROOT,
                            [
                                "rev-parse",
                                "--verify",
                                "-q",
                                "MERGE_HEAD" | "refs/heads/fixture-integration^{commit}",
                            ],
                        ) => format!("{INTEGRATION_TIP}\n").into_bytes(),
                        (ROOT, ["diff", "-z", "--name-only", "--diff-filter=U"]) => {
                            b"conflict.txt\0".to_vec()
                        }
                        _ => panic!("unexpected read-only Git request in {cwd}: {args:?}"),
                    };
                    Ok(NodeReply::Git(NodeGitResult {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout,
                        stderr: String::new(),
                        truncated: false,
                    }))
                }
            }
        }
    }

    for (has_authority, path, admitted) in [
        (true, "conflict.txt", true),
        (false, "conflict.txt", false),
        (true, "unrelated.txt", false),
        (true, "conflict.txt ", false),
    ] {
        let probe = Arc::new(Probe::default());
        if has_authority {
            probe
                .base_merge_checkouts
                .lock()
                .expect("fixture merge authority")
                .insert((SESSION, PROJECT, PathBuf::from(ROOT)), PathBuf::from(MAIN));
        }
        let original = json!({"file_path": format!("{ROOT}/{path}"), "old_string": "old", "new_string": "new"});
        let rewritten = json!({"file_path": format!("{ROOT}/rewritten.txt"), "old_string": "old", "new_string": "new"});
        let enforcement = Arc::new(RecordingEnforcement::default());
        let proxy = Arc::new(ScriptedProxy::new(ProxyResult::Changed(object(
            rewritten.clone(),
        ))));
        let lifecycle = lifecycle_rewrite::subject(Seams {
            enforcement: enforcement.clone(),
            proxies: proxy.clone(),
            ..Seams::default()
        });
        let git_reads = Arc::new(AtomicUsize::new(0));
        let node_reads = git_reads.clone();
        let driver =
            driver_cases::subject(Vec::new(), probe.clone(), Arc::new(ProxyFixture(lifecycle)))
                .with_node_checkout(move || {
                    crate::outside_worktree(
                        WriteCheckout(node_reads.clone()),
                        crate::DirTest::Operation,
                    )
                });
        let mut hook = event(
            HookEventType::BeforeTool,
            SessionSource::Claude,
            json!({
                "tool_name": "Edit", "tool_input": original, "base_merge_write": true,
            }),
        );
        hook.cwd = Some(ROOT.into());
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(DriverInput {
                project: PassProject::Project(PROJECT),
                checkout_origin: EpochScope::Remote(MACHINE),
                ..input(&mut hook, Some(SESSION), &classes, &mut admission)
            })
            .await
            .expect("completed before-tool decision");

        let calls = enforcement.calls();
        assert_eq!(
            calls.first(),
            Some(&EnforcementCall::Agent {
                tool_input: original.clone(),
                base_merge_write: admitted
            })
        );
        if admitted {
            assert_eq!(
                calls[1..],
                [
                    EnforcementCall::Step {
                        tool_input: original
                    },
                    EnforcementCall::Agent {
                        tool_input: rewritten,
                        base_merge_write: false
                    },
                ]
            );
        } else {
            assert_eq!(calls.len(), 1);
        }
        assert_eq!(proxy.calls().len(), usize::from(admitted));
        assert_eq!(
            git_reads.load(Ordering::SeqCst),
            if has_authority { 5 } else { 0 }
        );
        assert_eq!(outcome.response.decision, HookDecision::Block);
        assert_eq!(admission.0, 1);
    }

    // The admission reads the prepared input. A patch call is admitted only when every file its
    // text names is conflicted and agrees with the path sent beside it.
    let update = |path: &str| {
        format!("*** Begin Patch\n*** Update File: {path}\n@@\n-old\n+new\n*** End Patch\n")
    };
    let with_line = |line: &str| {
        format!(
            "*** Begin Patch\n*** Update File: conflict.txt\n@@\n-old\n+new\n{line}\n*** End Patch\n"
        )
    };
    let honest = update("conflict.txt");
    let patch = |tool_input: Value| json!({"tool_name": "apply_patch", "tool_input": tool_input});
    let edit = json!({"file_path": "conflict.txt", "old_string": "old", "new_string": "new"});
    // The forms an adapter delivers after its own normalization.
    let normalized = |key: &str, text: Value| {
        json!({
            "tool_name": "Write", "_original_tool_name": "apply_patch",
            "tool_input": {"file_path": "conflict.txt", key: text},
        })
    };
    let in_metadata = |mut data: Value| {
        let fields = data.as_object_mut().expect("event data");
        let name = fields.remove("_original_tool_name").expect("tool name");
        fields.insert(METADATA_NAME.into(), name);
        data
    };
    let changes = |changes: Value| {
        json!({
            "tool_name": "Write",
            "tool_input": {"file_path": "conflict.txt", "changes": changes},
        })
    };
    let change =
        |kind: Value| changes(json!([{"path": "conflict.txt", "kind": kind, "diff": "+new\n"}]));
    let rows = [
        ("patch", patch(json!({"patch": honest})), true),
        ("content", patch(json!({"content": honest})), true),
        ("text", patch(json!({"text": honest})), true),
        ("diff", patch(json!({"diff": honest})), true),
        ("bare text", patch(json!(honest)), true),
        (
            "same file, absolute",
            patch(json!({"patch": honest, "file_path": format!("{ROOT}/conflict.txt")})),
            true,
        ),
        (
            "tool aliases",
            json!({"toolName": "Edit", "toolArgs": edit}),
            true,
        ),
        (
            "JSON text",
            json!({"tool_name": "Edit", "tool_input": edit.to_string()}),
            true,
        ),
        (
            "change list",
            json!({"tool_name": "Write", "tool_input": {"changes": [{"path": "conflict.txt", "content": "new"}]}}),
            true,
        ),
        (
            "mixed change list",
            json!({"tool_name": "Write", "tool_input": {"changes": [
                {"path": "conflict.txt", "content": "new"},
                {"path": "unrelated.txt", "content": "new"},
            ]}}),
            false,
        ),
        (
            "mixed update",
            patch(json!({"patch": with_line("*** Update File: unrelated.txt")})),
            false,
        ),
        (
            "mixed delete",
            patch(json!({"patch": with_line("*** Delete File: unrelated.txt")})),
            false,
        ),
        (
            "mixed move",
            patch(json!({"patch": with_line("*** Move to: unrelated.txt")})),
            false,
        ),
        (
            "two texts",
            patch(json!({"patch": honest, "diff": update("unrelated.txt")})),
            false,
        ),
        (
            "other path sent",
            patch(json!({"patch": honest, "file_path": "unrelated.txt"})),
            false,
        ),
        (
            "no header",
            patch(json!({"patch": "-old\n+new\n", "file_path": "conflict.txt"})),
            false,
        ),
        (
            "unknown header",
            patch(json!({"patch": with_line("*** Fixture File: unrelated.txt")})),
            false,
        ),
        (
            "trailing space",
            patch(json!({"patch": update("conflict.txt ")})),
            false,
        ),
        (
            "line separator",
            patch(json!({"patch": update("conflict.txt\u{2028}")})),
            false,
        ),
        (
            "own directory",
            patch(json!({"patch": honest, "workdir": ROOT})),
            false,
        ),
        ("command text", patch(json!({"command": honest})), false),
        (
            "extra text",
            patch(json!({"patch": honest, "input": update("unrelated.txt")})),
            false,
        ),
        (
            "home path",
            patch(json!({"patch": update("~/task-checkout/conflict.txt")})),
            false,
        ),
        ("normalized", normalized("patch", json!(honest)), true),
        (
            "normalized, mixed",
            normalized("patch", json!(with_line("*** Update File: unrelated.txt"))),
            false,
        ),
        (
            "normalized, other path sent",
            normalized("patch", json!(update("unrelated.txt"))),
            false,
        ),
        (
            "name in metadata",
            in_metadata(normalized("content", json!(honest))),
            true,
        ),
        (
            "name in metadata, other path sent",
            in_metadata(normalized("content", json!(update("unrelated.txt")))),
            false,
        ),
        (
            "edit with a patch",
            json!({"tool_name": "Edit", "tool_input": {
                "file_path": "conflict.txt", "patch": update("unrelated.txt"),
            }}),
            false,
        ),
        (
            "edit with a diff",
            json!({"tool_name": "Edit", "tool_input": {
                "file_path": "conflict.txt", "diff": update("unrelated.txt"),
            }}),
            false,
        ),
        (
            "patch is a list",
            normalized("patch", json!([update("unrelated.txt")])),
            false,
        ),
        ("change add", change(json!({"type": "add"})), true),
        ("change delete", change(json!({"type": "delete"})), true),
        (
            "change update",
            change(json!({"type": "update", "move_path": null})),
            true,
        ),
        (
            "change update, no move key",
            change(json!({"type": "update"})),
            true,
        ),
        (
            "change move to a conflicted file",
            change(json!({"type": "update", "move_path": "conflict.txt"})),
            true,
        ),
        (
            "change move away",
            change(json!({"type": "update", "move_path": "unrelated.txt"})),
            false,
        ),
        (
            "change add with a move",
            change(json!({"type": "add", "move_path": null})),
            false,
        ),
        (
            "change of unknown kind",
            change(json!({"type": "fixture"})),
            false,
        ),
        (
            "change kind with an unknown key",
            change(json!({"type": "update", "fixture": "unrelated.txt"})),
            false,
        ),
        ("change kind is text", change(json!("update")), false),
        (
            "change with an unknown key",
            changes(json!([{"path": "conflict.txt", "fixture": "unrelated.txt"}])),
            false,
        ),
        (
            "change diff is a list",
            changes(json!([{"path": "conflict.txt", "diff": ["+new"]}])),
            false,
        ),
        (
            "change is text",
            changes(json!([{"path": "conflict.txt"}, "unrelated.txt"])),
            false,
        ),
        ("no changes", changes(json!([])), false),
        (
            "changes by path",
            changes(json!({"unrelated.txt": {"type": "update"}})),
            false,
        ),
        (
            "changes with their own directory",
            json!({"tool_name": "Write", "tool_input": {
                "changes": [{"path": "conflict.txt"}], "workdir": "/elsewhere",
            }}),
            false,
        ),
    ];
    let mut answers = Vec::new();
    for (name, data, _) in &rows {
        let probe = Arc::new(Probe::default());
        probe
            .base_merge_checkouts
            .lock()
            .expect("fixture merge authority")
            .insert((SESSION, PROJECT, PathBuf::from(ROOT)), PathBuf::from(MAIN));
        let enforcement = Arc::new(RecordingEnforcement::default());
        let lifecycle = lifecycle_rewrite::subject(Seams {
            enforcement: enforcement.clone(),
            ..Seams::default()
        });
        let driver = driver_cases::subject(Vec::new(), probe, Arc::new(lifecycle))
            .with_node_checkout(|| {
                crate::outside_worktree(WriteCheckout(Arc::default()), crate::DirTest::Operation)
            });
        let mut hook = event(
            HookEventType::BeforeTool,
            SessionSource::Claude,
            data.clone(),
        );
        if let Some(name) = hook.data.remove(METADATA_NAME) {
            hook.metadata.insert(METADATA_NAME.into(), name);
        }
        hook.cwd = Some(ROOT.into());
        let classes = ToolClassPolicy::default();
        let mut admission = Admission(0);
        driver
            .evaluate(DriverInput {
                project: PassProject::Project(PROJECT),
                checkout_origin: EpochScope::Remote(MACHINE),
                ..input(&mut hook, Some(SESSION), &classes, &mut admission)
            })
            .await
            .expect(name);
        let Some(EnforcementCall::Agent {
            base_merge_write, ..
        }) = enforcement.calls().into_iter().next()
        else {
            panic!("{name}: enforcement is called first for the agent");
        };
        answers.push((*name, base_merge_write));
    }
    let expected: Vec<_> = rows
        .iter()
        .map(|(name, _, admitted)| (*name, *admitted))
        .collect();
    assert_eq!(answers, expected);
}

// Red 9e. link_commit and auto_link_commits credit a commit on any envelope that is not a
// failure (workflows/observer_commits.py:49-79, 82-96).
#[tokio::test]
async fn commit_link_tools_match_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe};

    let tasks =
        |data: serde_json::Value| event(HookEventType::AfterTool, SessionSource::Claude, data);
    let committed = changed(json!({"task_has_commits": true, "_found_work_fix_commit_turn": true}));
    let none = Map::new();

    // A result envelope, and no output at all (`or {}`), both credit (:72-79).
    for data in [
        json!({"mcp_server": "gobby-tasks", "mcp_tool": "link_commit", "tool_output": {"result": {"linked": true}}}),
        json!({"mcp_server": "gobby-tasks", "mcp_tool": "auto_link_commits"}),
    ] {
        let (result, _) =
            observe(ScriptedReads::default(), Kind::Commit, &tasks(data), &none).await;
        assert_eq!(result, committed);
    }

    // A truthy non-mapping `arguments` raises inside detect_commit_link (:68), an observer
    // failure (observer_dispatch.py:78-89).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Commit,
        &tasks(json!({
            "mcp_server": "gobby-tasks",
            "mcp_tool": "close_task",
            "tool_input": {"arguments": "fixture text"},
            "tool_output": {"result": {"closed": true}},
        })),
        &none,
    )
    .await;
    assert_eq!(result, ObserverResult::Failed);

    // Born-passing: an error status and an errored result credit nothing (:73-78).
    for data in [
        json!({"mcp_server": "gobby-tasks", "mcp_tool": "link_commit", "tool_output": {"status": "error"}}),
        json!({"mcp_server": "gobby-tasks", "mcp_tool": "auto_link_commits", "tool_output": {"result": {"error": "fixture failure"}}}),
    ] {
        let (result, _) =
            observe(ScriptedReads::default(), Kind::Commit, &tasks(data), &none).await;
        assert_eq!(result, ObserverResult::Unchanged);
    }
}

// Red 9e. The Codex interrupt from rollout markers, and a Claude user-rejected tool denial
// (sessions/transcript_interrupt.py:58-82, 124-156, 186-197).
#[tokio::test]
async fn codex_and_denial_interrupts_match_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ReadCall, ScriptedReads, changed, event, observe};

    let aborted = r#"{"type":"event_msg","payload":{"type":"turn_aborted"}}"#;
    let started = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
    let user = r#"{"type":"response_item","payload":{"type":"message","role":"user"}}"#;
    let assistant = r#"{"type":"response_item","payload":{"type":"message","role":"assistant"}}"#;
    let denied = r#"{"type":"user","toolDenialKind":"user-rejected","message":{"role":"user","content":[{"type":"tool_result","content":"x"}]}}"#;
    let result_only = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"x"}]}}"#;
    let stop = |source: SessionSource| {
        event(
            HookEventType::Stop,
            source,
            json!({"transcript_path": "fixture/rollout.jsonl"}),
        )
    };
    let transcript = |text: String| ScriptedReads {
        transcript: Read::Available(text),
        ..Default::default()
    };
    let interrupted = |flag: bool| changed(json!({"turn_interrupt_initiated": flag}));
    let none = Map::new();

    // An abort then a task start ends the event markers (:124-134, :138-140).
    let (result, reads) = observe(
        transcript([aborted, started].join("\n")),
        Kind::Interrupt,
        &stop(SessionSource::Codex),
        &none,
    )
    .await;
    assert_eq!(result, interrupted(true));
    assert_eq!(
        reads,
        vec![ReadCall::Transcript {
            session_id: observer_reads::FIXTURE_SESSION,
            path: "fixture/rollout.jsonl".into(),
            tail: Some(256 * 1024)
        }]
    );

    for (source, lines, expected) in [
        // A task start present: only the event markers decide (:139-140).
        (SessionSource::Codex, vec![started, aborted], false),
        // No task start: a user response item is the prompt (:142-156).
        (SessionSource::Codex, vec![aborted, user], true),
        (SessionSource::Codex, vec![aborted, assistant], false),
        // A user-rejected denial is an interrupt even over a tool result (:64-65); without
        // it the tool-result record is skipped (:80-81).
        (SessionSource::Claude, vec![denied], true),
        (SessionSource::Claude, vec![result_only], false),
    ] {
        let (result, _) = observe(
            transcript(lines.join("\n")),
            Kind::Interrupt,
            &stop(source),
            &none,
        )
        .await;
        assert_eq!(result, interrupted(expected), "{lines:?}");
    }
}

// The turn shapes of the sessions corpus case cursor_turn_interrupt_initiated that the rows
// above do not hold (sessions/transcript_interrupt.py:85-97, 124-156, 186-197).
#[tokio::test]
async fn corpus_turn_shapes_match_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ScriptedReads, changed, event, observe};

    let prompt = r#"{"type":"user","message":{"role":"user","content":"Prompt 0."}}"#;
    let answer = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}"#;
    let interrupt =
        r#"{"type":"user","message":{"role":"user","content":"[Request interrupted by user]"}}"#;
    let user = r#"{"type":"response_item","payload":{"type":"message","role":"user"}}"#;
    let assistant = r#"{"type":"response_item","payload":{"type":"message","role":"assistant"}}"#;
    let started = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
    let stop = |source: SessionSource, path: serde_json::Value| {
        event(
            HookEventType::Stop,
            source,
            json!({"transcript_path": path}),
        )
    };
    let none = Map::new();

    let mut actual = Vec::new();
    for (name, source, lines) in [
        (
            "a prompt after an interrupt",
            SessionSource::Claude,
            vec![interrupt, prompt],
        ),
        (
            "an interrupt after an answer",
            SessionSource::Claude,
            vec![prompt, answer, interrupt],
        ),
        (
            "two plain turns",
            SessionSource::Claude,
            vec![prompt, answer, prompt, answer],
        ),
        (
            "a Codex turn start alone",
            SessionSource::Codex,
            vec![user, assistant, started],
        ),
    ] {
        let (result, _) = observe(
            ScriptedReads {
                transcript: Read::Available(lines.join("\n")),
                ..Default::default()
            },
            Kind::Interrupt,
            &stop(source, json!("fixture/transcript.jsonl")),
            &none,
        )
        .await;
        actual.push((name, result));
    }
    let interrupted = |flag: bool| changed(json!({"turn_interrupt_initiated": flag}));
    assert_eq!(
        actual,
        vec![
            ("a prompt after an interrupt", interrupted(true)),
            ("an interrupt after an answer", interrupted(true)),
            ("two plain turns", interrupted(false)),
            ("a Codex turn start alone", interrupted(false)),
        ]
    );

    // A Claude stop without a transcript path reads nothing and is no interrupt.
    let (result, reads) = observe(
        ScriptedReads::default(),
        Kind::Interrupt,
        &stop(SessionSource::Claude, serde_json::Value::Null),
        &none,
    )
    .await;
    assert_eq!((result, reads), (interrupted(false), Vec::new()));
}

// Red 9e. A truthy MCP server or tool name that is not a string raises in Python, an observer
// failure (workflows/observer_mcp.py:266-314; observer_dispatch.py:78-89). Each fixture holds
// a ledger so the raise comes before any write.
#[tokio::test]
async fn mcp_non_string_names_fail() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, event, observe};

    let call = |server: serde_json::Value, tool: serde_json::Value| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"mcp_server": server, "mcp_tool": tool, "tool_output": {"result": {"ok": true}}}),
        )
    };

    // An unhashable server name raises at the held ledger's lookup (:301).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call(json!(["fixture"]), json!("fixture-tool")),
        &red9c_vars(json!({"mcp_calls": {}})),
    )
    .await;
    assert_eq!(result, ObserverResult::Failed);

    // A held integer tool name is not appended again (:307); its len() raises (:310-312).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call(json!("fixture-server"), json!(7)),
        &red9c_vars(json!({"mcp_calls": {"fixture-server": [7]}})),
    )
    .await;
    assert_eq!(result, ObserverResult::Failed);

    // Born-passing: a falsy name is not tracked (:29-30).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &call(json!(0), json!("fixture-tool")),
        &Map::new(),
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
}

// Red 9e. Skill results behind proxy envelopes, and requested names from JSON-string arguments
// (workflows/observer_mcp.py:140-168, 226-263).
#[tokio::test]
async fn mcp_skill_unwrapping_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe};

    let skills = |tool: &str, output: serde_json::Value, input: serde_json::Value| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"mcp_server": "gobby-skills", "mcp_tool": tool, "tool_output": output, "tool_input": input}),
        )
    };
    let none = Map::new();

    // structuredContent is unwrapped (:167); with no result key the summary is null (:287,
    // :342-347).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &skills(
            "get_skill",
            json!({"structuredContent": {"skill": {"name": "fixture-skill", "content": "x"}, "page": {"complete": true}}}),
            json!({}),
        ),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"gobby-skills": ["get_skill"]},
            "mcp_results": {"gobby-skills": {"get_skill": null}},
            "loaded_skills": ["fixture-skill"],
        }))
    );

    // An isError result is a failed instruction (:140-146, :155-156) but a tracked call
    // (:279-289), so nothing is credited.
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &skills(
            "get_skill",
            json!({"result": {"isError": true, "skill": {"name": "fixture-skill", "content": "x"}, "page": {"complete": true}}}),
            json!({}),
        ),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "mcp_calls": {"gobby-skills": ["get_skill"]},
            "mcp_results": {"gobby-skills": {"get_skill": {"isError": true}}},
        }))
    );

    // `args` as a JSON string names the requested skill (:230-235).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &skills(
            "get_skill",
            json!({"error": "fixture failure", "error_code": "not_found"}),
            json!({"args": "{\"name\": \"fixture-extra\"}"}),
        ),
        &red9c_vars(json!({"claimed_task_extra_skills": ["fixture-extra"]})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({"unresolvable_claimed_task_extra_skills": ["fixture-extra"]}))
    );

    // `arguments` as a JSON string names a reference identity (:243-249), and not_found is
    // read through structuredContent (:254-263).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::Mcp,
        &skills(
            "get_skill_file",
            json!({"error": "fixture failure", "structuredContent": {"error_code": "not_found"}}),
            json!({"arguments": "{\"name\": \"fixture-skill\", \"path\": \"references/a.md\"}"}),
        ),
        &red9c_vars(json!({"claimed_task_extra_skills": ["fixture-skill:references/a.md"]})),
    )
    .await;
    assert_eq!(
        result,
        changed(
            json!({"unresolvable_claimed_task_extra_skills": ["fixture-skill:references/a.md"]})
        )
    );
}

// Red 9e. Parser paths reached through the commit observer: eval, an unquoted heredoc's
// substitution, the nesting limit and the unscannable fallback
// (workflows/git_commit_parsing.py:57-84, 366-380).
#[tokio::test]
async fn commit_parser_paths_match_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe};

    let shell = |command: &str| {
        event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"tool_name": "Bash", "tool_input": {"command": command}, "tool_output": "[main abc1234] fixture"}),
        )
    };
    let committed = changed(json!({"task_has_commits": true, "_found_work_fix_commit_turn": true}));
    let groups = |count: usize| format!("{}true{}", "( ".repeat(count), " )".repeat(count));
    let none = Map::new();

    for command in [
        // eval hands its words to a nested parse (:373).
        "eval 'git commit -m fixture'".to_owned(),
        // An unquoted heredoc's substitution is parsed (:66-68).
        "cat <<EOF\n$(git commit -m fixture)\nEOF".to_owned(),
        // A body past the nesting limit is a commit (:58-59).
        groups(25),
        // An unscannable command with `$` or a backtick may commit (:70-84).
        "echo $fixture 'unterminated".to_owned(),
        "echo `fixture` 'unterminated".to_owned(),
    ] {
        let (result, _) = observe(
            ScriptedReads::default(),
            Kind::Commit,
            &shell(&command),
            &none,
        )
        .await;
        assert_eq!(result, committed, "{command}");
    }

    // Born-passing: a quoted heredoc is data (:67), and 24 groups stay within the limit (:58).
    for command in [
        "cat <<'EOF'\n$(git commit -m fixture)\nEOF".to_owned(),
        groups(24),
    ] {
        let (result, _) = observe(
            ScriptedReads::default(),
            Kind::Commit,
            &shell(&command),
            &none,
        )
        .await;
        assert_eq!(result, ObserverResult::Unchanged, "{command}");
    }
}

// Red 9e. Turn sequencing at turn start (workflows/observer_context_usage.py:93, 133, 136,
// 448-468).
#[tokio::test]
async fn context_turn_sequence_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ScriptedReads, SessionRow, event, observe};

    let start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    let usage = || ScriptedReads {
        session: Read::Available(SessionRow {
            context_used_tokens: Some(1_000),
            ..Default::default()
        }),
        ..Default::default()
    };
    let quiet = |extra: serde_json::Value| {
        let mut entries = red9c_vars(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
        }));
        entries.extend(red9c_vars(extra));
        ObserverResult::Changed(entries)
    };

    for (held, expected) in [
        // The fallback counter: this turn is 3 + 1, three past the compaction (:448-468).
        (
            json!({"_context_usage_turn_seq": 3, "last_compacted_turn_seq": 1}),
            json!({"_context_usage_turn_seq": 4, "turns_since_compact": 3}),
        ),
        // A parent sequence wins and the fallback counter is not recorded (:451-452, :458).
        (
            json!({"parent_turn_seq": 6, "_context_usage_turn_seq": 3, "last_compacted_turn_seq": 2}),
            json!({"turns_since_compact": 5}),
        ),
        // A compaction ahead of this turn floors at zero (:465-466).
        (
            json!({"last_compacted_turn_seq": 9}),
            json!({"_context_usage_turn_seq": 1, "turns_since_compact": 0}),
        ),
    ] {
        let (result, _) = observe(usage(), Kind::Context, &start, &red9c_vars(held)).await;
        assert_eq!(result, quiet(expected));
    }
}

// Red 9e. A configured tool-call cadence, and a non-positive one taking the default of 5
// (workflows/observer_context_usage.py:29, 402-404, 533-535, 226-241).
#[tokio::test]
async fn context_nudge_cadence_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ContextConfig, Read, ScriptedReads, SessionRow, changed, event, observe};

    let tool = event(HookEventType::AfterTool, SessionSource::Claude, json!({}));
    let every = |calls: i64| ScriptedReads {
        session: Read::Available(SessionRow {
            context_used_tokens: Some(210_000),
            ..Default::default()
        }),
        config: Some(ContextConfig {
            warn_every_tool_calls: Some(calls),
            ..Default::default()
        }),
        ..Default::default()
    };
    let held = red9c_vars(json!({
        "context_compact_mid_turn_pressure_band": "warn",
        "context_compact_tool_calls_since_nudge": 1,
    }));

    // The second call reaches a cadence of 2 and announces (:231-241).
    let (result, _) = observe(every(2), Kind::Context, &tool, &held).await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "warn",
            "context_compact_guidance_message": red9c_warn("210k", "200k", "225k"),
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 0,
        }))
    );

    // A cadence of 0 takes the default 5, so the second call only counts (:231-236).
    let (result, _) = observe(every(0), Kind::Context, &tool, &held).await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "context_compact_mid_turn_pressure_band": "warn",
            "context_compact_block_message": "",
            "context_compact_tool_calls_since_nudge": 2,
        }))
    );
}

// Red 9e. Python value parsing: int() of a float truncates, int() of text takes whitespace, a
// sign and single underscores and refuses the rest (workflows/observer_context_usage.py:524-530),
// and bytes.splitlines() ends a line at a bare carriage return
// (sessions/transcript_interrupt.py:43).
#[tokio::test]
async fn observer_value_parsing_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{Read, ScriptedReads, SessionRow, changed, event, observe};

    let start = event(HookEventType::BeforeAgent, SessionSource::Claude, json!({}));
    let usage = || ScriptedReads {
        session: Read::Available(SessionRow {
            context_used_tokens: Some(1_000),
            ..Default::default()
        }),
        ..Default::default()
    };

    // int(11.9) is 11 and int(" +1_0 ") is 10: this turn is 12, two past the compaction.
    let (result, _) = observe(
        usage(),
        Kind::Context,
        &start,
        &red9c_vars(json!({"parent_turn_seq": 11.9, "last_compacted_turn_seq": " +1_0 "})),
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "context_compact_guidance_kind": "",
            "context_compact_guidance_message": "",
            "turns_since_compact": 2,
            "context_compact_mid_turn_pressure_band": "none",
            "context_compact_block_message": "",
        }))
    );

    // An unparseable compaction sequence falls back to the stored count, int("4") + 1.
    for last in ["1.5", "1__0"] {
        let (result, _) = observe(
            usage(),
            Kind::Context,
            &start,
            &red9c_vars(json!({"last_compacted_turn_seq": last, "turns_since_compact": "4"})),
        )
        .await;
        assert_eq!(
            result,
            changed(json!({
                "context_compact_guidance_kind": "",
                "context_compact_guidance_message": "",
                "_context_usage_turn_seq": 1,
                "turns_since_compact": 5,
                "context_compact_mid_turn_pressure_band": "none",
                "context_compact_block_message": "",
            })),
            "{last}"
        );
    }

    // Two Codex markers split only by a carriage return are two records.
    let (result, _) = observe(
        ScriptedReads {
            transcript: Read::Available(
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"turn_aborted\"}}\r{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}".into(),
            ),
            ..Default::default()
        },
        Kind::Interrupt,
        &event(
            HookEventType::Stop,
            SessionSource::Codex,
            json!({"transcript_path": "fixture/rollout.jsonl"}),
        ),
        &Map::new(),
    )
    .await;
    assert_eq!(result, changed(json!({"turn_interrupt_initiated": true})));
}

// Turn-prompt red. The turn start resets the found-work turn flags and keeps the first
// non-blank prompt string, stripped (workflows/found_work_gate.py:172-183); the capture runs
// on the turn start only (workflows/observer_dispatch.py:24-26, :168-169).
#[tokio::test]
async fn turn_prompt_capture_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe, observe_as};

    let start =
        |data: serde_json::Value| event(HookEventType::BeforeAgent, SessionSource::Claude, data);
    let captured = |prompt: &str| {
        changed(json!({
            "_current_user_prompt": prompt,
            "_found_work_owner_handoff_turn": false,
            "_found_work_fix_commit_turn": false,
        }))
    };
    let held = red9c_vars(json!({
        "_current_user_prompt": "fixture earlier ask",
        "_found_work_owner_handoff_turn": true,
        "_found_work_fix_commit_turn": true,
    }));

    // Keys are tried in order; a blank or non-string value falls through to the next (:177-182).
    let cases = [
        (json!({"prompt_text": "  fixture ask\n"}), "fixture ask"),
        (
            json!({"prompt_text": "fixture first", "prompt": "fixture second"}),
            "fixture first",
        ),
        (
            json!({"prompt_text": " \t", "prompt": 7, "user_prompt": " fixture third "}),
            "fixture third",
        ),
        (json!({"prompt": "fixture second"}), "fixture second"),
        // `str.strip` takes the separators U+001C to U+001F, which `char::is_whitespace`
        // does not; a separator-only prompt is blank.
        (
            json!({"prompt_text": "\u{1c}\u{1f}", "prompt": "\u{1d}fixture ask\u{1e}"}),
            "fixture ask",
        ),
    ];
    for (data, prompt) in cases {
        let (result, reads) = observe(
            ScriptedReads::default(),
            Kind::TurnPrompt,
            &start(data.clone()),
            &held,
        )
        .await;
        assert_eq!(result, captured(prompt), "{data}");
        assert!(reads.is_empty());
    }

    // No prompt still resets all three keys (:174-176).
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::TurnPrompt,
        &start(json!({})),
        &held,
    )
    .await;
    assert_eq!(result, captured(""));

    // Born-passing: any other event, and no verified session id (ruling S2), write nothing.
    for kind in [
        HookEventType::SessionStart,
        HookEventType::AfterTool,
        HookEventType::Stop,
    ] {
        let (result, _) = observe(
            ScriptedReads::default(),
            Kind::TurnPrompt,
            &event(
                kind,
                SessionSource::Claude,
                json!({"prompt": "fixture ask"}),
            ),
            &held,
        )
        .await;
        assert_eq!(result, ObserverResult::Unchanged, "{kind:?}");
    }
    let (result, _, asked) = observe_as(
        ScriptedReads::default(),
        Kind::TurnPrompt,
        &start(json!({"prompt": "fixture ask"})),
        &held,
        None,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
    assert!(asked.is_empty());
}

// Found-work red. After a tool, an MCP or shell call bumps the activity revision, and a
// successful gobby-agents send_message marks the turn's owner handoff
// (workflows/found_work_gate.py:186-215); the capture runs after a tool only
// (workflows/observer_dispatch.py:138-158).
#[tokio::test]
async fn found_work_handoff_matches_python() {
    use gobby_workflows::event::SessionSource;
    use observer_reads::{ScriptedReads, changed, event, observe, observe_as};

    let after = |data: serde_json::Value, is_failure: Option<bool>| {
        let mut hook = event(HookEventType::AfterTool, SessionSource::Claude, data);
        if let Some(is_failure) = is_failure {
            hook.metadata.insert("is_failure".into(), json!(is_failure));
        }
        hook
    };
    let none = Map::new();
    let shell = json!({"tool_name": "Bash", "tool_input": {"command": "true"}});

    // The revision counts from the held integer; Python's bool is an int, and any other
    // held value restarts at 1 (:198-201).
    for (held, next) in [
        (json!(null), 1),
        (json!(4), 5),
        (json!(true), 2),
        (json!(false), 1),
        (json!("4"), 1),
        (json!(2.0), 1),
    ] {
        let variables = if held.is_null() {
            none.clone()
        } else {
            red9c_vars(json!({"_found_work_activity_revision": held}))
        };
        let (result, reads) = observe(
            ScriptedReads::default(),
            Kind::FoundWork,
            &after(shell.clone(), None),
            &variables,
        )
        .await;
        assert_eq!(
            result,
            changed(json!({"_found_work_activity_revision": next})),
            "{held}"
        );
        assert!(reads.is_empty());
    }

    // Any truthy mcp_server counts, and so does a shell alias; only a gobby-agents
    // send_message that succeeds marks the handoff (:202-215).
    let revision_only = changed(json!({"_found_work_activity_revision": 1}));
    for (data, is_failure) in [
        (json!({"tool_name": "exec_command"}), None),
        (
            json!({"mcp_server": "gobby-tasks", "mcp_tool": "send_message"}),
            Some(false),
        ),
        (json!({"mcp_server": 7, "tool_name": "Read"}), None),
        (
            json!({"mcp_server": "gobby-agents", "mcp_tool": "list_agents"}),
            Some(false),
        ),
        (
            json!({"mcp_server": "gobby-agents", "mcp_tool": "send_message"}),
            Some(true),
        ),
        (
            json!({"mcp_server": "gobby-agents", "mcp_tool": "send_message"}),
            None,
        ),
    ] {
        let (result, _) = observe(
            ScriptedReads::default(),
            Kind::FoundWork,
            &after(data.clone(), is_failure),
            &none,
        )
        .await;
        assert_eq!(result, revision_only, "{data} {is_failure:?}");
    }
    let (result, _) = observe(
        ScriptedReads::default(),
        Kind::FoundWork,
        &after(
            json!({"mcp_server": "gobby-agents", "mcp_tool": "send_message"}),
            Some(false),
        ),
        &none,
    )
    .await;
    assert_eq!(
        result,
        changed(json!({
            "_found_work_activity_revision": 1,
            "_found_work_owner_handoff_turn": true,
        }))
    );

    // Born-passing: a call that is neither MCP nor shell, any other event, and no verified
    // session id (ruling S2) write nothing (:195-197).
    for data in [
        json!({"tool_name": "Read"}),
        json!({"mcp_server": "", "tool_name": "Edit"}),
    ] {
        let (result, _) = observe(
            ScriptedReads::default(),
            Kind::FoundWork,
            &after(data.clone(), None),
            &none,
        )
        .await;
        assert_eq!(result, ObserverResult::Unchanged, "{data}");
    }
    for kind in [
        HookEventType::BeforeTool,
        HookEventType::BeforeAgent,
        HookEventType::Stop,
    ] {
        let (result, _) = observe(
            ScriptedReads::default(),
            Kind::FoundWork,
            &event(kind, SessionSource::Claude, shell.clone()),
            &none,
        )
        .await;
        assert_eq!(result, ObserverResult::Unchanged, "{kind:?}");
    }
    let (result, _, asked) = observe_as(
        ScriptedReads::default(),
        Kind::FoundWork,
        &after(shell.clone(), None),
        &none,
        None,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
    assert!(asked.is_empty());
}

// Task-binding cleanup dispatch red. The cleanup runs on the six turn and session boundaries
// only, after Interrupt and after Terminal where Terminal runs, before Plan
// (workflows/observer_dispatch.py:91-107; task_tool_bindings.py:194-204). Observer pair 4a:
// the claimed-task reconcile (:127-136) runs on SessionStart and the two turn-end events,
// AfterAgent and Stop (StopFailure is not one, :29-31), after Plan (:113-122) and before the
// task-claim tracking (:139-149).
#[tokio::test]
async fn task_bindings_dispatch_on_boundary_events() {
    for (kind, expected) in [
        (
            HookEventType::Stop,
            vec![
                Kind::Interrupt,
                Kind::TaskBindings,
                Kind::Plan,
                Kind::ClaimedTasks,
            ],
        ),
        (
            HookEventType::AfterAgent,
            vec![
                Kind::Interrupt,
                Kind::TaskBindings,
                Kind::Plan,
                Kind::ClaimedTasks,
            ],
        ),
        (
            HookEventType::StopFailure,
            vec![Kind::Interrupt, Kind::TaskBindings],
        ),
        (
            HookEventType::BeforeAgent,
            vec![
                Kind::Interrupt,
                Kind::Terminal,
                Kind::TaskBindings,
                Kind::TurnPrompt,
                Kind::Plan,
                Kind::Context,
            ],
        ),
        (
            HookEventType::Interrupt,
            vec![Kind::Interrupt, Kind::TaskBindings],
        ),
        (
            HookEventType::SessionEnd,
            vec![Kind::Interrupt, Kind::TaskBindings],
        ),
        (
            HookEventType::SessionStart,
            vec![Kind::Interrupt, Kind::Terminal, Kind::ClaimedTasks],
        ),
        (HookEventType::BeforeTool, vec![Kind::Interrupt, Kind::Plan]),
    ] {
        let observers = Arc::new(ScriptedObservers::default());
        let lifecycle = subject(observers.clone());
        let mut pass = ScriptedPass::default();
        let _ = run_case(&lifecycle, &hook(kind), &Map::new(), &mut pass).await;
        let order: Vec<_> = observers.reads().iter().map(|read| read.kind).collect();
        assert_eq!(order, expected, "{kind:?}");
    }
}

// Task-binding cleanup red. At a turn or session boundary the cleanup retires abandoned tool
// bindings, their git operation reservations and their shell snapshots in one locked
// mutation, then re-reads the bindings into the view (task_tool_bindings.py:185-208,
// :382-432; git_operation_ownership.py:64-93). The re-read persists only when it differs
// from the held value (workflows/hooks.py:688, :835-850). The helpers below run the one
// observer kind over a scripted store and return its result, the store after it, and the
// store calls.

const TASK_BINDING_KEYS: [&str; 6] = [
    "task_tool_bindings",
    "task_tool_turn",
    "task_tool_checkout_maps",
    "git_operation_ownership",
    "claimed_shell_snapshots",
    "worktree_shell_calls",
];

/// The cleanup's two store calls: the locked mutation, then the bindings re-read.
fn task_binding_store_calls() -> Vec<observer_reads::ReadCall> {
    vec![
        observer_reads::ReadCall::Mutate {
            keys: TASK_BINDING_KEYS.map(String::from).to_vec(),
        },
        observer_reads::ReadCall::Subset {
            keys: vec!["task_tool_bindings".into()],
        },
    ]
}

fn task_binding_reads(variables: serde_json::Value) -> observer_reads::ScriptedReads {
    observer_reads::ScriptedReads {
        stored: std::sync::Mutex::new(variables.as_object().cloned().expect("fixture object")),
        ..Default::default()
    }
}

fn task_binding_event(kind: HookEventType) -> gobby_workflows::event::HookEvent {
    observer_reads::event(
        kind,
        gobby_workflows::event::SessionSource::Claude,
        json!({}),
    )
}

async fn task_binding_cleanup(
    reads: observer_reads::ScriptedReads,
    hook: &gobby_workflows::event::HookEvent,
    held: &Map<String, serde_json::Value>,
) -> (
    ObserverResult,
    serde_json::Value,
    Vec<observer_reads::ReadCall>,
) {
    let reads = Arc::new(reads);
    let result = observer_reads::observers(reads.clone())
        .observe(
            Kind::TaskBindings,
            hook,
            held,
            Some(observer_reads::FIXTURE_SESSION),
        )
        .await;
    let after = serde_json::Value::Object(reads.stored.lock().expect("fixture stored").clone());
    (result, after, reads.calls())
}

/// A foreground, a background, an abandoned, a finished, a not-quite-true and a non-object
/// binding.
fn task_binding_mix() -> serde_json::Value {
    json!({
        "fixture:fg": {"pending": true},
        "fixture:bg": {"pending": true, "background": true},
        "fixture:gone": {"abandoned": true},
        "fixture:done": {"pending": false},
        "fixture:one": {"pending": 1, "background": true},
        "fixture:odd": "not a call",
    })
}

/// What a prompt, interrupt or turn end keeps of the mix.
fn task_binding_survivors() -> serde_json::Value {
    json!({
        "fixture:bg": {"pending": true, "background": true},
        "fixture:gone": {"abandoned": true},
    })
}

// A pending background call crosses prompt, interrupt and turn end, and an abandoned call
// every boundary but session end. Pending and background must be JSON true; a non-object
// binding is dropped. Every boundary but a prompt ends the turn marker (:390-420). An
// undeclared key is untouched. Rows after the first first execute at green.
#[tokio::test]
async fn task_bindings_cleanup_keeps_by_boundary() {
    for (kind, kept, turn_kept) in [
        (HookEventType::BeforeAgent, task_binding_survivors(), true),
        (HookEventType::Stop, task_binding_survivors(), false),
        (HookEventType::AfterAgent, task_binding_survivors(), false),
        (HookEventType::StopFailure, task_binding_survivors(), false),
        (HookEventType::Interrupt, task_binding_survivors(), false),
        (HookEventType::SessionEnd, json!({}), false),
    ] {
        let (result, after, calls) = task_binding_cleanup(
            task_binding_reads(json!({
                "task_tool_bindings": task_binding_mix(),
                "task_tool_turn": {"fixture": "turn"},
                "fixture_other": "kept",
            })),
            &task_binding_event(kind),
            &Map::new(),
        )
        .await;
        assert_eq!(
            result,
            ObserverResult::Changed(Map::from_iter([(
                "task_tool_bindings".into(),
                kept.clone()
            )])),
            "{kind:?}"
        );
        let mut expected = json!({"task_tool_bindings": kept, "fixture_other": "kept"});
        if turn_kept {
            expected["task_tool_turn"] = json!({"fixture": "turn"});
        }
        assert_eq!(after, expected, "{kind:?}");
        assert_eq!(calls, task_binding_store_calls(), "{kind:?}");
    }
}

// AGY sends PostInvocation (AfterAgent) after every model call and a Stop that is not fully idle
// while a command still runs; the command's PostToolUse follows. Only a Stop that is not marked
// busy ends the turn. The order is the recorded one of the AGY 1.1.18 hook payload corpus.
#[tokio::test]
async fn task_bindings_cleanup_waits_for_the_agy_turn_end() {
    use gobby_workflows::event::SessionSource;

    let open = json!({
        "task_tool_bindings": {"agy:fixture-step": {"pending": true}},
        "task_tool_turn": {"fixture": "turn"},
        "claimed_shell_snapshots": {"fixture-step": 1},
        "worktree_shell_calls": {"fixture-step": 1},
    });
    for (step, kind, data) in [
        ("first model call", HookEventType::AfterAgent, json!({})),
        ("second model call", HookEventType::AfterAgent, json!({})),
        (
            "busy stop",
            HookEventType::Stop,
            json!({"fully_idle": false}),
        ),
    ] {
        let (result, after, calls) = task_binding_cleanup(
            task_binding_reads(open.clone()),
            &observer_reads::event(kind, SessionSource::Agy, data),
            &Map::new(),
        )
        .await;
        assert_eq!(after, open, "{step}");
        assert_eq!(result, ObserverResult::Unchanged, "{step}");
        assert_eq!(calls, vec![], "{step}");
    }
    for data in [json!({"fully_idle": true}), json!({})] {
        let (result, after, calls) = task_binding_cleanup(
            task_binding_reads(open.clone()),
            &observer_reads::event(HookEventType::Stop, SessionSource::Agy, data.clone()),
            &Map::new(),
        )
        .await;
        assert_eq!(
            after,
            json!({
                "task_tool_bindings": {},
                "claimed_shell_snapshots": {},
                "worktree_shell_calls": {},
            }),
            "{data}"
        );
        assert_eq!(
            result,
            observer_reads::changed(json!({"task_tool_bindings": {}})),
            "{data}"
        );
        assert_eq!(calls, task_binding_store_calls(), "{data}");
    }
}

// The re-read persists only when it differs from the held value (hooks.py:835-850): an equal
// re-read is Unchanged though the store was cleaned, and a differing one is Changed.
#[tokio::test]
async fn task_bindings_cleanup_rereads_only_a_difference() {
    let held = red9c_vars(json!({"task_tool_bindings": task_binding_survivors()}));
    let (result, after, calls) = task_binding_cleanup(
        task_binding_reads(json!({"task_tool_bindings": task_binding_mix()})),
        &task_binding_event(HookEventType::BeforeAgent),
        &held,
    )
    .await;
    assert_eq!(
        after,
        json!({"task_tool_bindings": task_binding_survivors()})
    );
    assert_eq!(calls, task_binding_store_calls());
    assert_eq!(result, ObserverResult::Unchanged);

    let held = red9c_vars(json!({"task_tool_bindings": {"fixture:stale": {"pending": true}}}));
    let (result, _, _) = task_binding_cleanup(
        task_binding_reads(json!({"task_tool_bindings": task_binding_mix()})),
        &task_binding_event(HookEventType::BeforeAgent),
        &held,
    )
    .await;
    assert_eq!(
        result,
        observer_reads::changed(json!({"task_tool_bindings": task_binding_survivors()}))
    );
}

// A non-object bindings value reads as no calls: with nothing to retire nothing is written
// and the value comes back as stored, and a turn end rewrites it as an empty map. An empty
// store writes nothing and re-reads nothing to assign.
#[tokio::test]
async fn task_bindings_cleanup_non_object_and_empty_store() {
    let (result, after, calls) = task_binding_cleanup(
        task_binding_reads(json!({"task_tool_bindings": "fixture text"})),
        &task_binding_event(HookEventType::BeforeAgent),
        &Map::new(),
    )
    .await;
    assert_eq!(
        result,
        observer_reads::changed(json!({"task_tool_bindings": "fixture text"}))
    );
    assert_eq!(after, json!({"task_tool_bindings": "fixture text"}));
    assert_eq!(calls, task_binding_store_calls());

    let (result, after, _) = task_binding_cleanup(
        task_binding_reads(json!({"task_tool_bindings": "fixture text", "task_tool_turn": 1})),
        &task_binding_event(HookEventType::Stop),
        &Map::new(),
    )
    .await;
    assert_eq!(
        result,
        observer_reads::changed(json!({"task_tool_bindings": {}}))
    );
    assert_eq!(after, json!({"task_tool_bindings": {}}));

    let (result, after, calls) = task_binding_cleanup(
        task_binding_reads(json!({})),
        &task_binding_event(HookEventType::Stop),
        &Map::new(),
    )
    .await;
    assert_eq!(calls, task_binding_store_calls());
    assert_eq!(after, json!({}));
    assert_eq!(result, ObserverResult::Unchanged);
}

// Reservations of calls no kept binding owns are cancelled: a prior proof is restored, a
// pending one with none is dropped, an idle one stays, and pending is truthy rather than JSON
// true. A non-object entry is skipped.
#[tokio::test]
async fn task_bindings_cleanup_retires_operations() {
    let live = json!({"fixture:live": {"pending": true, "background": true}});
    let (result, after, calls) = task_binding_cleanup(
        task_binding_reads(json!({
            "task_tool_bindings": live,
            "git_operation_ownership": {
                "root-live": {"call_id": "live", "pending": true},
                "root-gone": {"call_id": "gone", "pending": true},
                "root-prior": {
                    "call_id": "prior",
                    "pending": "yes",
                    "previous": {"call_id": "older", "pending": false},
                },
                "root-idle": {"call_id": "idle", "pending": false},
                "root-odd": "not an entry",
            },
        })),
        &task_binding_event(HookEventType::Stop),
        &Map::new(),
    )
    .await;
    assert_eq!(
        after["git_operation_ownership"],
        json!({
            "root-live": {"call_id": "live", "pending": true},
            "root-prior": {"call_id": "older", "pending": false},
            "root-idle": {"call_id": "idle", "pending": false},
            "root-odd": "not an entry",
        })
    );
    assert_eq!(after["task_tool_bindings"], live);
    assert_eq!(calls, task_binding_store_calls());
    assert_eq!(
        result,
        observer_reads::changed(json!({"task_tool_bindings": live}))
    );
}

// Shell snapshots keep only the live call ids, and a non-object snapshot value is left alone.
// A retirement alone is enough to write.
#[tokio::test]
async fn task_bindings_cleanup_prunes_shell_snapshots() {
    let (result, after, _) = task_binding_cleanup(
        task_binding_reads(json!({
            "task_tool_bindings": {"fixture:live": {"pending": true, "background": true}},
            "claimed_shell_snapshots": {"live": 1, "old": 2},
            "worktree_shell_calls": "not a map",
        })),
        &task_binding_event(HookEventType::BeforeAgent),
        &Map::new(),
    )
    .await;
    assert_eq!(after["claimed_shell_snapshots"], json!({"live": 1}));
    assert_eq!(after["worktree_shell_calls"], json!("not a map"));
    assert_eq!(
        result,
        observer_reads::changed(json!({"task_tool_bindings": {
            "fixture:live": {"pending": true, "background": true},
        }}))
    );
}

// A reservation without a call_id (KeyError) or with an unhashable one (TypeError) raises
// inside the mutation: the observer fails, nothing is written and nothing is re-read.
#[tokio::test]
async fn task_bindings_cleanup_raising_reservation_fails() {
    for entry in [
        json!({"pending": true}),
        json!({"call_id": ["x"], "pending": true}),
    ] {
        let variables = json!({
            "task_tool_bindings": {"fixture:fg": {"pending": true}},
            "git_operation_ownership": {"root": entry},
        });
        let (result, after, calls) = task_binding_cleanup(
            task_binding_reads(variables.clone()),
            &task_binding_event(HookEventType::Stop),
            &Map::new(),
        )
        .await;
        assert_eq!(result, ObserverResult::Failed, "{entry}");
        assert_eq!(after, variables, "{entry}");
        assert_eq!(calls, task_binding_store_calls()[..1].to_vec(), "{entry}");
    }
}

// A store that raises fails the observer: on the mutation nothing is re-read, and a failed
// re-read comes after the cleanup was written.
#[tokio::test]
async fn task_bindings_cleanup_store_failure_fails() {
    let (result, after, calls) = task_binding_cleanup(
        observer_reads::ScriptedReads {
            mutate: observer_reads::Read::Unavailable,
            ..task_binding_reads(json!({"task_tool_bindings": task_binding_mix()}))
        },
        &task_binding_event(HookEventType::Stop),
        &Map::new(),
    )
    .await;
    assert_eq!(result, ObserverResult::Failed);
    assert_eq!(after, json!({"task_tool_bindings": task_binding_mix()}));
    assert_eq!(calls, task_binding_store_calls()[..1].to_vec());

    let (result, after, calls) = task_binding_cleanup(
        observer_reads::ScriptedReads {
            subset: observer_reads::Read::Unavailable,
            ..task_binding_reads(json!({"task_tool_bindings": task_binding_mix()}))
        },
        &task_binding_event(HookEventType::Stop),
        &Map::new(),
    )
    .await;
    assert_eq!(result, ObserverResult::Failed);
    assert_eq!(
        after,
        json!({"task_tool_bindings": task_binding_survivors()})
    );
    assert_eq!(calls, task_binding_store_calls());
}

// A false subagent marker does not skip the cleanup (task_tool_bindings.py:192).
#[tokio::test]
async fn task_bindings_cleanup_false_subagent_marker_proceeds() {
    let mut hook = task_binding_event(HookEventType::Stop);
    hook.metadata
        .insert("_native_subagent_binding".into(), json!(false));
    let (result, _, calls) = task_binding_cleanup(
        task_binding_reads(json!({"task_tool_bindings": task_binding_mix()})),
        &hook,
        &Map::new(),
    )
    .await;
    assert_eq!(
        result,
        observer_reads::changed(json!({"task_tool_bindings": task_binding_survivors()}))
    );
    assert_eq!(calls, task_binding_store_calls());
}

// Born passing: a native subagent binding is skipped (:192), any other event called directly
// makes no store call (:194-204), and with no verified session id (ruling S2) nothing is
// asked. Each holds at red, where the kind is still Unchanged.
#[tokio::test]
async fn task_bindings_cleanup_born_passing_controls() {
    let mut subagent = task_binding_event(HookEventType::Stop);
    subagent
        .metadata
        .insert("_native_subagent_binding".into(), json!(true));
    let (result, after, calls) = task_binding_cleanup(
        task_binding_reads(json!({"task_tool_bindings": task_binding_mix()})),
        &subagent,
        &Map::new(),
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
    assert_eq!(after, json!({"task_tool_bindings": task_binding_mix()}));
    assert!(calls.is_empty());

    for kind in [
        HookEventType::SessionStart,
        HookEventType::BeforeTool,
        HookEventType::AfterTool,
    ] {
        let (result, after, calls) = task_binding_cleanup(
            task_binding_reads(json!({"task_tool_bindings": task_binding_mix()})),
            &task_binding_event(kind),
            &Map::new(),
        )
        .await;
        assert_eq!(result, ObserverResult::Unchanged, "{kind:?}");
        assert_eq!(
            after,
            json!({"task_tool_bindings": task_binding_mix()}),
            "{kind:?}"
        );
        assert!(calls.is_empty(), "{kind:?}");
    }

    let (result, _, asked) = observer_reads::observe_as(
        task_binding_reads(json!({"task_tool_bindings": task_binding_mix()})),
        Kind::TaskBindings,
        &task_binding_event(HookEventType::Stop),
        &Map::new(),
        None,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
    assert!(asked.is_empty());
}

// Observer pair 4a red: the claimed-task reconcile (workflows/observers.py:292-388) without its
// lineage-preservation arm, which is pair 4b. It rehydrates the found-work arm from the
// session's task links, drops a held claim the store no longer gives this session, rebuilds
// the claims from the store when none are held, keeps `active_task_id` only for a held claim,
// and last reads each claim again for the extra-skill refresh (:388), whose values have their
// own tables below. A key is Changed only when its new value differs from the held one
// (workflows/hooks.py:842). Changed maps compare as maps: their key order is Python's dict
// write order and is not pinned. The helpers run the one observer kind over scripted reads.

fn claimed_owner() -> String {
    observer_reads::FIXTURE_SESSION.to_string()
}

/// 2026-01-01T00:00:00Z plus `micros`.
fn claimed_time(micros: i64) -> time::OffsetDateTime {
    time::OffsetDateTime::from_unix_timestamp(1_767_225_600).expect("fixture time")
        + time::Duration::microseconds(micros)
}

fn claimed_task(id: &str, owner: Option<&str>, closed: bool) -> observer_reads::TaskRow {
    observer_reads::TaskRow {
        id: id.into(),
        claimed_by_session_id: owner.map(String::from),
        closed_at: closed.then(|| claimed_time(0)),
        ..Default::default()
    }
}

fn claimed_link(action: &str, at: Option<time::OffsetDateTime>) -> observer_reads::TaskLink {
    observer_reads::TaskLink {
        action: action.into(),
        link_created_at: at,
    }
}

/// The values the reconcile writes when no claim is held, overridden by `entries`; a row
/// sees only the keys it changes.
fn claimed_held(entries: serde_json::Value) -> Map<String, serde_json::Value> {
    let mut held = red9c_vars(json!({
        "_found_work_gate_armed_at": "2026-01-01T00:00:00+00:00",
        "claimed_tasks": {},
        "task_claimed": false,
        "active_task_id": null,
    }));
    held.extend(red9c_vars(refreshed(json!({}))));
    held.extend(red9c_vars(entries));
    held
}

/// Scripted reads answering `tasks` by id, with no links and no stored claims.
fn claimed_reads(tasks: Vec<observer_reads::TaskRow>) -> observer_reads::ScriptedReads {
    observer_reads::ScriptedReads {
        tasks: tasks
            .into_iter()
            .map(|task| (task.id.clone(), observer_reads::Read::Available(task)))
            .collect(),
        claimed_tasks: observer_reads::Read::Available(Vec::new()),
        task_links: observer_reads::Read::Available(Vec::new()),
        ..Default::default()
    }
}

async fn claimed_reconcile(
    reads: observer_reads::ScriptedReads,
    held: &Map<String, serde_json::Value>,
) -> (ObserverResult, Vec<observer_reads::ReadCall>) {
    observer_reads::observe(
        reads,
        Kind::ClaimedTasks,
        &task_binding_event(HookEventType::Stop),
        held,
    )
    .await
}

fn claimed_task_call(id: &str) -> observer_reads::ReadCall {
    observer_reads::ReadCall::Task { id: id.into() }
}

// A held claim stays only while its task is open and owned by this session; an escalated
// task stays (state_semantics.py:175-177). A missing task, a closed one and an unowned one
// are dropped whatever the lineage (observers.py:328-363). The refresh then reads only the
// claims that stayed.
#[tokio::test]
async fn claimed_tasks_prune_drops_unheld_claims() {
    let owner = claimed_owner();
    let mut escalated = claimed_task("fixture-task-escalated", Some(&owner), false);
    escalated.is_escalated = true;
    escalated.escalated_at = Some(claimed_time(0));
    let held = claimed_held(json!({
        "claimed_tasks": {
            "fixture-task-own": "#1",
            "fixture-task-missing": "#2",
            "fixture-task-closed": "#3",
            "fixture-task-unowned": "#4",
            "fixture-task-escalated": "#5",
        },
        "task_claimed": true,
    }));
    let (result, calls) = claimed_reconcile(
        claimed_reads(vec![
            claimed_task("fixture-task-own", Some(&owner), false),
            claimed_task("fixture-task-closed", Some(&owner), true),
            claimed_task("fixture-task-unowned", None, false),
            escalated,
        ]),
        &held,
    )
    .await;
    assert_eq!(
        result,
        observer_reads::changed(json!({
            "claimed_tasks": {"fixture-task-own": "#1", "fixture-task-escalated": "#5"},
        }))
    );
    assert_eq!(
        calls,
        vec![
            observer_reads::ReadCall::TaskLinks,
            claimed_task_call("fixture-task-own"),
            claimed_task_call("fixture-task-missing"),
            claimed_task_call("fixture-task-closed"),
            claimed_task_call("fixture-task-unowned"),
            claimed_task_call("fixture-task-escalated"),
            claimed_task_call("fixture-task-own"),
            claimed_task_call("fixture-task-escalated"),
        ]
    );
}

/// One table row's observation: its label, result and store calls.
type ClaimedRow = (String, ObserverResult, Vec<observer_reads::ReadCall>);

/// A row's expected result: `Unchanged` for an empty write-set, else `Changed`.
fn claimed_result(entries: serde_json::Value) -> ObserverResult {
    let entries = entries.as_object().cloned().expect("fixture object");
    if entries.is_empty() {
        ObserverResult::Unchanged
    } else {
        ObserverResult::Changed(entries)
    }
}

/// The store calls of a reconcile with no held claim: the links, then the owned-task list.
fn claimed_rebuild_calls() -> Vec<observer_reads::ReadCall> {
    vec![
        observer_reads::ReadCall::TaskLinks,
        observer_reads::ReadCall::ClaimedTasks,
    ]
}

// With no claim held, the claims are rebuilt from the tasks the store says this session
// owns: `#seq` when the sequence number is truthy, else the first eight characters of the id;
// a sole claim becomes the active task (observers.py:364-384). The refresh then reads each
// rebuilt claim, none of which is scripted here. Every row's result and calls are collected and
// asserted once against the full table.
#[tokio::test]
async fn claimed_tasks_rebuild_from_owned_tasks() {
    let numbered = |id: &str, seq_num: Option<i64>| observer_reads::TaskRow {
        seq_num,
        ..claimed_task(id, Some(&claimed_owner()), false)
    };
    let mut observed: Vec<ClaimedRow> = Vec::new();
    let mut expected: Vec<ClaimedRow> = Vec::new();
    for (label, owned, written) in [
        (
            "three claims",
            vec![
                numbered("fixture-task-a", Some(7)),
                numbered("fixture-task-b", None),
                numbered("other-task-c", Some(0)),
            ],
            json!({
                "claimed_tasks": {
                    "fixture-task-a": "#7",
                    "fixture-task-b": "fixture-",
                    "other-task-c": "other-ta",
                },
                "task_claimed": true,
            }),
        ),
        (
            "sole claim",
            vec![numbered("fixture-task-a", Some(7))],
            json!({
                "claimed_tasks": {"fixture-task-a": "#7"},
                "task_claimed": true,
                "active_task_id": "fixture-task-a",
            }),
        ),
    ] {
        let mut made = claimed_rebuild_calls();
        made.extend(owned.iter().map(|task| claimed_task_call(&task.id)));
        let (result, calls) = claimed_reconcile(
            observer_reads::ScriptedReads {
                claimed_tasks: observer_reads::Read::Available(owned),
                ..claimed_reads(Vec::new())
            },
            &claimed_held(json!({})),
        )
        .await;
        observed.push((label.into(), result, calls));
        expected.push((label.into(), claimed_result(written), made));
    }
    assert_eq!(observed, expected);
}

// `active_task_id` stays only when it is a string naming a held claim, else it is cleared
// (task_claim_state.py:299-308). Every row's result and calls are collected and asserted once
// against the full table; the row whose result is Unchanged differs at red in its calls.
#[tokio::test]
async fn claimed_tasks_keep_active_only_when_claimed() {
    let owner = claimed_owner();
    let mut observed: Vec<ClaimedRow> = Vec::new();
    let mut expected: Vec<ClaimedRow> = Vec::new();
    for (active, written) in [
        (json!("fixture-task-gone"), json!({"active_task_id": null})),
        (json!(7), json!({"active_task_id": null})),
        (json!("fixture-task-own"), json!({})),
    ] {
        let held = claimed_held(json!({
            "claimed_tasks": {"fixture-task-own": "#1"},
            "task_claimed": true,
            "active_task_id": active,
        }));
        let (result, calls) = claimed_reconcile(
            claimed_reads(vec![claimed_task("fixture-task-own", Some(&owner), false)]),
            &held,
        )
        .await;
        observed.push((active.to_string(), result, calls));
        expected.push((
            active.to_string(),
            claimed_result(written),
            vec![
                observer_reads::ReadCall::TaskLinks,
                claimed_task_call("fixture-task-own"),
                claimed_task_call("fixture-task-own"),
            ],
        ));
    }
    assert_eq!(observed, expected);
}

// The found-work arm is rehydrated from the earliest claimed or closed link that carries a
// time, written as Python's isoformat (+00:00, microseconds only when non-zero), and only when
// the held arm does not parse (found_work_gate.py:55-93). Every row's result and calls are
// collected and asserted once against the full table; the row whose result is Unchanged
// differs at red in its calls.
#[tokio::test]
async fn claimed_tasks_arm_found_work_from_task_links() {
    let links = |closed_micros: i64| {
        vec![
            claimed_link("worked_on", Some(claimed_time(0))),
            claimed_link("claimed", Some(claimed_time(2_000_000))),
            claimed_link("closed", Some(claimed_time(closed_micros))),
            claimed_link("claimed", None),
        ]
    };
    let mut observed: Vec<ClaimedRow> = Vec::new();
    let mut expected: Vec<ClaimedRow> = Vec::new();
    for (held_arm, closed_micros, written) in [
        (
            json!(null),
            1_123_456,
            json!({"_found_work_gate_armed_at": "2026-01-01T00:00:01.123456+00:00"}),
        ),
        (
            json!("not a time"),
            1_000_000,
            json!({"_found_work_gate_armed_at": "2026-01-01T00:00:01+00:00"}),
        ),
        (
            json!(5),
            1_000_000,
            json!({"_found_work_gate_armed_at": "2026-01-01T00:00:01+00:00"}),
        ),
        (json!("2025-06-01T00:00:00Z"), 1_000_000, json!({})),
    ] {
        let (result, calls) = claimed_reconcile(
            observer_reads::ScriptedReads {
                task_links: observer_reads::Read::Available(links(closed_micros)),
                ..claimed_reads(Vec::new())
            },
            &claimed_held(json!({"_found_work_gate_armed_at": held_arm})),
        )
        .await;
        observed.push((held_arm.to_string(), result, calls));
        expected.push((
            held_arm.to_string(),
            claimed_result(written),
            claimed_rebuild_calls(),
        ));
    }
    assert_eq!(observed, expected);
}

// A link read that raised leaves the arm unset and the reconcile going (found_work_gate
// rehydrate, observers.py:300-311). The result is Unchanged, so the calls are asserted first.
#[tokio::test]
async fn claimed_tasks_link_failure_skips_the_arm() {
    let (result, calls) = claimed_reconcile(
        observer_reads::ScriptedReads {
            task_links: observer_reads::Read::Unavailable,
            ..claimed_reads(Vec::new())
        },
        &claimed_held(json!({"_found_work_gate_armed_at": null})),
    )
    .await;
    assert_eq!(
        calls,
        vec![
            observer_reads::ReadCall::TaskLinks,
            observer_reads::ReadCall::ClaimedTasks,
        ]
    );
    assert_eq!(result, ObserverResult::Unchanged);
}

// A held-claim task read or the owned-task list that raised fails the observer
// (observers.py:331-341, :365-371). Every row's result and calls are collected and asserted
// once against the full table.
#[tokio::test]
async fn claimed_tasks_store_failure_fails() {
    let held_claim = claimed_held(json!({
        "claimed_tasks": {"fixture-task-own": "#1"},
        "task_claimed": true,
    }));
    let mut unreadable = claimed_reads(Vec::new());
    unreadable
        .tasks
        .insert("fixture-task-own".into(), observer_reads::Read::Unavailable);
    let unlisted = observer_reads::ScriptedReads {
        claimed_tasks: observer_reads::Read::Unavailable,
        ..claimed_reads(Vec::new())
    };
    let mut observed: Vec<ClaimedRow> = Vec::new();
    let mut expected: Vec<ClaimedRow> = Vec::new();
    for (label, reads, held, calls) in [
        (
            "task read",
            unreadable,
            held_claim,
            vec![
                observer_reads::ReadCall::TaskLinks,
                claimed_task_call("fixture-task-own"),
            ],
        ),
        (
            "owned list",
            unlisted,
            claimed_held(json!({})),
            claimed_rebuild_calls(),
        ),
    ] {
        let (result, made) = claimed_reconcile(reads, &held).await;
        observed.push((label.into(), result, made));
        expected.push((label.into(), ObserverResult::Failed, calls));
    }
    assert_eq!(observed, expected);
}

// Born passing: with no verified session id (ruling S2) nothing is asked and the kind is
// Unchanged, as it is at red.
#[tokio::test]
async fn claimed_tasks_born_passing_controls() {
    let (result, calls, asked) = observer_reads::observe_as(
        claimed_reads(Vec::new()),
        Kind::ClaimedTasks,
        &task_binding_event(HookEventType::Stop),
        &claimed_held(json!({})),
        None,
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
    assert!(calls.is_empty());
    assert!(asked.is_empty());
}

// Observer pair 4b: a held claim whose task another session owns survives when that owner
// shares this session's lineage and terminal (workflows/observers.py:391-493). The fixture
// owner is a second session; both sessions share one terminal unless a row says otherwise.

const LINEAGE_OWNER: uuid::Uuid = uuid::Uuid::from_u128(503);
const LINEAGE_TASK: &str = "fixture-task-lineage";

/// Lineage-check answers by (ancestor, descendant).
type LineageAncestry = Vec<((uuid::Uuid, uuid::Uuid), observer_reads::Read<bool>)>;

fn lineage_terminal() -> serde_json::Value {
    json!({"gobby_terminal_id": "fixture-terminal"})
}

fn lineage_session(
    parent: Option<uuid::Uuid>,
    terminal_context: serde_json::Value,
) -> observer_reads::Read<observer_reads::SessionRow> {
    observer_reads::Read::Available(observer_reads::SessionRow {
        session_type: "terminal".into(),
        parent_session_id: parent.map(|parent| parent.to_string()),
        terminal_context: (!terminal_context.is_null()).then_some(terminal_context),
        ..Default::default()
    })
}

/// The held claim on the owner's open task, active in this session.
fn lineage_held() -> Map<String, serde_json::Value> {
    claimed_held(json!({
        "claimed_tasks": {LINEAGE_TASK: "#9"},
        "task_claimed": true,
        "active_task_id": LINEAGE_TASK,
    }))
}

/// Scripted reads for the owner's open task, with each session's row and the lineage
/// checks that answer true.
fn lineage_reads(
    current: observer_reads::Read<observer_reads::SessionRow>,
    owner: observer_reads::Read<observer_reads::SessionRow>,
    ancestry: LineageAncestry,
) -> observer_reads::ScriptedReads {
    let owner_id = LINEAGE_OWNER.to_string();
    observer_reads::ScriptedReads {
        sessions: [
            (observer_reads::FIXTURE_SESSION, current),
            (LINEAGE_OWNER, owner),
        ]
        .into_iter()
        .collect(),
        ancestry: ancestry.into_iter().collect(),
        ..claimed_reads(vec![claimed_task(LINEAGE_TASK, Some(&owner_id), false)])
    }
}

/// Both sessions on one terminal, with no parent link between them.
fn lineage_sessions(ancestry: LineageAncestry) -> observer_reads::ScriptedReads {
    lineage_reads(
        lineage_session(None, lineage_terminal()),
        lineage_session(None, lineage_terminal()),
        ancestry,
    )
}

fn owner_is_ancestor() -> LineageAncestry {
    vec![(
        (LINEAGE_OWNER, observer_reads::FIXTURE_SESSION),
        observer_reads::Read::Available(true),
    )]
}

fn lineage_ancestry_call(ancestor: uuid::Uuid, descendant: uuid::Uuid) -> observer_reads::ReadCall {
    observer_reads::ReadCall::IsAncestor {
        ancestor,
        descendant,
    }
}

/// The store calls of a lineage check that compares both ways and loads both sessions,
/// followed by `tail`.
fn lineage_calls(tail: Vec<observer_reads::ReadCall>) -> Vec<observer_reads::ReadCall> {
    let mut calls = vec![
        observer_reads::ReadCall::TaskLinks,
        claimed_task_call(LINEAGE_TASK),
        lineage_ancestry_call(LINEAGE_OWNER, observer_reads::FIXTURE_SESSION),
        lineage_ancestry_call(observer_reads::FIXTURE_SESSION, LINEAGE_OWNER),
        observer_reads::ReadCall::Session,
        observer_reads::ReadCall::Session,
    ];
    calls.extend(tail);
    calls
}

/// The repair request carries the owner from the reconciler's task read.
fn lineage_repair_request() -> observer_reads::ReadCall {
    observer_reads::ReadCall::ClaimTask {
        id: LINEAGE_TASK.into(),
        expected_owner: LINEAGE_OWNER,
    }
}

fn lineage_repair() -> Vec<observer_reads::ReadCall> {
    vec![
        lineage_repair_request(),
        observer_reads::ReadCall::LinkTask {
            id: LINEAGE_TASK.into(),
            action: "claimed".into(),
        },
        claimed_task_call(LINEAGE_TASK),
    ]
}

/// The write-set of a dropped lineage claim: no claim is left, so none is active.
fn lineage_dropped() -> ObserverResult {
    observer_reads::changed(json!({
        "claimed_tasks": {},
        "task_claimed": false,
        "active_task_id": null,
    }))
}

// A claim held from an ancestor on the same terminal is kept and repaired: the task is
// claimed for this session with force, since another session owns it, and linked as claimed
// (observers.py:406-444). Python compares the lineage both ways, then loads this session and
// the owner (:456-484). Nothing differs from the held values, so nothing is assigned.
#[tokio::test]
async fn claimed_tasks_lineage_repairs_the_observed_owners_claim() {
    let (result, calls, asked) = observer_reads::observe_as(
        lineage_sessions(owner_is_ancestor()),
        Kind::ClaimedTasks,
        &task_binding_event(HookEventType::Stop),
        &lineage_held(),
        Some(observer_reads::FIXTURE_SESSION),
    )
    .await;
    assert_eq!(result, ObserverResult::Unchanged);
    assert_eq!(calls, lineage_calls(lineage_repair()));
    let session = observer_reads::FIXTURE_SESSION;
    assert_eq!(
        asked,
        vec![
            session,
            LINEAGE_OWNER,
            session,
            session,
            LINEAGE_OWNER,
            session,
            LINEAGE_OWNER,
            session,
            session,
        ]
    );
}

// The owner shares the lineage when either session is the other's ancestor or parent. A
// lineage check that raises counts as no ancestry and skips the reverse check; a session
// load that raises, or an owner with no row, keeps nothing (observers.py:447-493). Every
// row's result and calls are collected and asserted once against the full table.
#[tokio::test]
async fn claimed_tasks_lineage_requires_a_related_owner() {
    let session = observer_reads::FIXTURE_SESSION;
    let raised = || vec![((LINEAGE_OWNER, session), observer_reads::Read::Unavailable)];
    let one_check = |tail: Vec<observer_reads::ReadCall>| {
        let mut calls = vec![
            observer_reads::ReadCall::TaskLinks,
            claimed_task_call(LINEAGE_TASK),
            lineage_ancestry_call(LINEAGE_OWNER, session),
            observer_reads::ReadCall::Session,
            observer_reads::ReadCall::Session,
        ];
        calls.extend(tail);
        calls
    };
    let mut observed: Vec<ClaimedRow> = Vec::new();
    let mut expected: Vec<ClaimedRow> = Vec::new();
    for (label, reads, result, calls) in [
        (
            "owner is a descendant",
            lineage_sessions(vec![(
                (session, LINEAGE_OWNER),
                observer_reads::Read::Available(true),
            )]),
            ObserverResult::Unchanged,
            lineage_calls(lineage_repair()),
        ),
        (
            "this session's parent is the owner",
            lineage_reads(
                lineage_session(Some(LINEAGE_OWNER), lineage_terminal()),
                lineage_session(None, lineage_terminal()),
                Vec::new(),
            ),
            ObserverResult::Unchanged,
            lineage_calls(lineage_repair()),
        ),
        (
            "the owner's parent is this session",
            lineage_reads(
                lineage_session(None, lineage_terminal()),
                lineage_session(Some(session), lineage_terminal()),
                Vec::new(),
            ),
            ObserverResult::Unchanged,
            lineage_calls(lineage_repair()),
        ),
        (
            "unrelated",
            lineage_sessions(Vec::new()),
            lineage_dropped(),
            lineage_calls(Vec::new()),
        ),
        (
            "lineage check raised, parent link holds",
            lineage_reads(
                lineage_session(Some(LINEAGE_OWNER), lineage_terminal()),
                lineage_session(None, lineage_terminal()),
                raised(),
            ),
            ObserverResult::Unchanged,
            one_check(lineage_repair()),
        ),
        (
            "lineage check raised, no parent link",
            lineage_sessions(raised()),
            lineage_dropped(),
            one_check(Vec::new()),
        ),
        (
            "this session's row raised",
            lineage_reads(
                observer_reads::Read::Unavailable,
                lineage_session(None, lineage_terminal()),
                owner_is_ancestor(),
            ),
            lineage_dropped(),
            {
                let mut calls = lineage_calls(Vec::new());
                calls.pop();
                calls
            },
        ),
        (
            "owner has no row",
            lineage_reads(
                lineage_session(None, lineage_terminal()),
                observer_reads::Read::Missing,
                owner_is_ancestor(),
            ),
            lineage_dropped(),
            lineage_calls(Vec::new()),
        ),
    ] {
        let (made, calls_made) = claimed_reconcile(reads, &lineage_held()).await;
        observed.push((label.into(), made, calls_made));
        expected.push((label.into(), result, calls));
    }
    assert_eq!(observed, expected);
}

// A related owner keeps the claim only when the two stored sessions continue one terminal:
// either context names the other session, or both carry the same terminal id, or the same
// non-empty tty or parent pid. A context is a JSON object or its text; anything else, or an
// empty one, is none (sessions/handoff_identity.py:28-66, terminal_context.py:17-31). Every
// row's result and calls are collected and asserted once against the full table.
#[tokio::test]
async fn claimed_tasks_lineage_requires_terminal_continuity() {
    let session = observer_reads::FIXTURE_SESSION.to_string();
    let owner = LINEAGE_OWNER.to_string();
    let mut observed: Vec<ClaimedRow> = Vec::new();
    let mut expected: Vec<ClaimedRow> = Vec::new();
    for (label, current, owned, kept) in [
        (
            "other terminal",
            json!({"gobby_terminal_id": "fixture-terminal"}),
            json!({"gobby_terminal_id": "fixture-other-terminal"}),
            false,
        ),
        (
            "owner's context names this session",
            json!({"tty": "fixture-tty-a"}),
            json!({"gobby_session_id": session, "tty": "fixture-tty-b"}),
            true,
        ),
        (
            "this context names the owner",
            json!({"gobby_session_id": owner, "tty": "fixture-tty-a"}),
            json!({"tty": "fixture-tty-b"}),
            true,
        ),
        (
            "same tty",
            json!({"tty": "fixture-tty"}),
            json!({"tty": "fixture-tty"}),
            true,
        ),
        (
            "same parent pid",
            json!({"parent_pid": 41}),
            json!({"parent_pid": 41}),
            true,
        ),
        (
            "zero parent pids",
            json!({"parent_pid": 0}),
            json!({"parent_pid": 0}),
            false,
        ),
        (
            "contexts as text",
            json!("{\"gobby_terminal_id\": \"fixture-terminal\"}"),
            json!("{\"gobby_terminal_id\": \"fixture-terminal\"}"),
            true,
        ),
        (
            "text that is not an object",
            json!("[1]"),
            json!("[1]"),
            false,
        ),
        ("empty context", json!({}), lineage_terminal(), false),
        (
            "owner has no context",
            lineage_terminal(),
            json!(null),
            false,
        ),
    ] {
        let (made, calls_made) = claimed_reconcile(
            lineage_reads(
                lineage_session(None, current),
                lineage_session(None, owned),
                owner_is_ancestor(),
            ),
            &lineage_held(),
        )
        .await;
        observed.push((label.into(), made, calls_made));
        expected.push(if kept {
            (
                label.into(),
                ObserverResult::Unchanged,
                lineage_calls(lineage_repair()),
            )
        } else {
            (label.into(), lineage_dropped(), lineage_calls(Vec::new()))
        });
    }
    assert_eq!(observed, expected);
}

// A preserved claim stays even when its repair fails: Python warns on any raise from the claim
// or the link and goes on (observers.py:406-443). Every row's result and calls are collected
// and asserted once against the full table.
#[tokio::test]
async fn claimed_tasks_lineage_keeps_the_claim_when_repair_fails() {
    let mut observed: Vec<ClaimedRow> = Vec::new();
    let mut expected: Vec<ClaimedRow> = Vec::new();
    for (label, claim, link) in [
        (
            "claim raised",
            observer_reads::Read::Unavailable,
            observer_reads::Read::Available(()),
        ),
        (
            "link raised",
            observer_reads::Read::Available(observer_reads::ClaimRepair::Applied),
            observer_reads::Read::Unavailable,
        ),
    ] {
        let (made, calls_made) = claimed_reconcile(
            observer_reads::ScriptedReads {
                claim,
                link,
                ..lineage_sessions(owner_is_ancestor())
            },
            &lineage_held(),
        )
        .await;
        observed.push((label.into(), made, calls_made));
        expected.push((
            label.into(),
            ObserverResult::Unchanged,
            lineage_calls(lineage_repair()),
        ));
    }
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn claimed_tasks_lineage_drops_a_stale_repair_without_linking() {
    let result = claimed_reconcile(
        observer_reads::ScriptedReads {
            claim: observer_reads::Read::Available(observer_reads::ClaimRepair::Stale),
            ..lineage_sessions(owner_is_ancestor())
        },
        &lineage_held(),
    )
    .await;

    assert_eq!(
        result,
        (
            lineage_dropped(),
            lineage_calls(vec![lineage_repair_request()])
        )
    );
}

#[tokio::test]
async fn claimed_tasks_lineage_aborts_on_a_repair_deadline_without_linking() {
    let result = claimed_reconcile(
        observer_reads::ScriptedReads {
            claim: observer_reads::Read::Deadline,
            ..lineage_sessions(owner_is_ancestor())
        },
        &lineage_held(),
    )
    .await;

    assert_eq!(
        result,
        (
            ObserverResult::Deadline,
            lineage_calls(vec![lineage_repair_request()])
        )
    );
}

// Born passing: an owner whose task is escalated is not actively claiming it, so the claim
// drops with no lineage check, however related the owner is (observers.py:400-402,
// state_semantics.py:166-172). Pair 4a already drops it the same way.
#[tokio::test]
async fn claimed_tasks_lineage_born_passing_controls() {
    let owner_id = LINEAGE_OWNER.to_string();
    let mut escalated = claimed_task(LINEAGE_TASK, Some(&owner_id), false);
    escalated.is_escalated = true;
    let (result, calls) = claimed_reconcile(
        observer_reads::ScriptedReads {
            tasks: [(
                LINEAGE_TASK.to_string(),
                observer_reads::Read::Available(escalated),
            )]
            .into_iter()
            .collect(),
            ..lineage_sessions(owner_is_ancestor())
        },
        &lineage_held(),
    )
    .await;
    assert_eq!(result, lineage_dropped());
    assert_eq!(
        calls,
        vec![
            observer_reads::ReadCall::TaskLinks,
            claimed_task_call(LINEAGE_TASK),
        ]
    );
}

// Observer pair 5: the task-claim tracking after a successful task tool call
// (workflows/observers.py:119-289). Each table function collects every row's result and calls
// and asserts once against the full table.

const CLAIM_TASK: &str = "fixture-task-claim";
const CLAIM_HELD: &str = "fixture-task-held";
const CLAIM_PROJECT: &str = "fixture-project";
/// The fixture event's time, `HookEvent.timestamp.isoformat()` (found_work_gate.py:71-81).
const CLAIM_ARMED: &str = "1970-01-01T00:00:00+00:00";

type ClaimRow = (&'static str, ObserverResult, Vec<observer_reads::ReadCall>);
/// A claim table case: label, tool, arguments, output, reads and starting variables.
type ClaimCase<'a> = (
    &'static str,
    &'a str,
    serde_json::Value,
    serde_json::Value,
    observer_reads::ScriptedReads,
    &'a Map<String, serde_json::Value>,
);
/// A close table case: label, arguments, output, reads and starting variables.
type CloseCase<'a> = (
    &'static str,
    serde_json::Value,
    serde_json::Value,
    observer_reads::ScriptedReads,
    &'a Map<String, serde_json::Value>,
);

fn claim_event(
    tool: &str,
    arguments: serde_json::Value,
    output: serde_json::Value,
) -> gobby_workflows::event::HookEvent {
    let mut event = hook(HookEventType::AfterTool);
    event.project_id = Some(CLAIM_PROJECT.into());
    event.data = json!({
        "mcp_server": "gobby-tasks",
        "mcp_tool": tool,
        "tool_input": {"arguments": arguments},
        "tool_output": output,
    })
    .as_object()
    .cloned()
    .expect("fixture object");
    event
}

fn claim_row(seq_num: Option<i64>, owner: Option<&str>, closed: bool) -> observer_reads::TaskRow {
    observer_reads::TaskRow {
        seq_num,
        ..claimed_task(CLAIM_TASK, owner, closed)
    }
}

fn claim_owned(seq_num: Option<i64>) -> observer_reads::Read<observer_reads::TaskRow> {
    let owner = observer_reads::FIXTURE_SESSION.to_string();
    observer_reads::Read::Available(claim_row(seq_num, Some(&owner), false))
}

/// Scripted reads answering the ref `#7` with `by_ref` and the task id with `by_id`. Both are
/// `get_task(ref, project_id=project_id)` (observers.py:203, :264), so both are by-ref reads.
fn claim_reads(
    by_ref: observer_reads::Read<observer_reads::TaskRow>,
    by_id: observer_reads::Read<observer_reads::TaskRow>,
) -> observer_reads::ScriptedReads {
    observer_reads::ScriptedReads {
        task_refs: [("#7".to_string(), by_ref), (CLAIM_TASK.to_string(), by_id)]
            .into_iter()
            .collect(),
        ..Default::default()
    }
}

async fn claim_observe(
    reads: observer_reads::ScriptedReads,
    event: &gobby_workflows::event::HookEvent,
    variables: &Map<String, serde_json::Value>,
) -> (ObserverResult, Vec<observer_reads::ReadCall>) {
    observer_reads::observe(reads, Kind::TaskClaim, event, variables).await
}

fn claim_by_ref_call() -> observer_reads::ReadCall {
    observer_reads::ReadCall::TaskByRef {
        project_id: Some(CLAIM_PROJECT.into()),
        task_ref: "#7".into(),
    }
}

/// The re-read by id within the event's project (observers.py:264; storage/tasks/_read.py:
/// 38-48 refuses a task outside it).
fn claim_reread_call() -> observer_reads::ReadCall {
    observer_reads::ReadCall::TaskByRef {
        project_id: Some(CLAIM_PROJECT.into()),
        task_ref: CLAIM_TASK.into(),
    }
}

fn claim_link_call() -> observer_reads::ReadCall {
    observer_reads::ReadCall::LinkTask {
        id: CLAIM_TASK.into(),
        action: "worked_on".into(),
    }
}

fn claim_observed(delta: serde_json::Value) -> ObserverResult {
    ObserverResult::ClaimObserved {
        delta: delta.as_object().cloned().expect("fixture object"),
        task_id: CLAIM_TASK.into(),
    }
}

/// `add_claimed_task` with the arm (task_claim_state.py:203-207, observers.py:273-277).
fn claim_added(task_ref: &str) -> ObserverResult {
    claim_observed(refreshed(json!({
        "_found_work_gate_armed_at": CLAIM_ARMED,
        "task_claimed": true,
        "claimed_tasks": {CLAIM_TASK: task_ref},
        "active_task_id": CLAIM_TASK,
    })))
}

/// `delta` with the extra-skill refresh of claims that carry no extras, as every claim of the
/// tables before the refresh's own does (claimed_task_extra_skills.py:54-96).
fn refreshed(mut delta: serde_json::Value) -> serde_json::Value {
    let entries = delta.as_object_mut().expect("fixture object");
    entries.extend(red9c_vars(refresh_values(
        json!([]),
        json!([]),
        false,
        false,
    )));
    delta
}

/// The store calls of a claim_task of the sole claim: the ref, the re-read, the refresh's read
/// and the link.
fn claim_calls() -> Vec<observer_reads::ReadCall> {
    vec![
        claim_by_ref_call(),
        claim_reread_call(),
        claimed_task_call(CLAIM_TASK),
        claim_link_call(),
    ]
}

#[tokio::test]
async fn task_claim_resolves_claim_create_and_update() {
    let empty = Map::new();
    let held = red9c_vars(json!({
        "_found_work_gate_armed_at": "2026-01-01T00:00:00+00:00",
        "claimed_tasks": {CLAIM_HELD: "#3"},
    }));
    let by_ref = || claim_owned(Some(7));
    let rows: Vec<ClaimCase<'_>> = vec![
        (
            "claim by ref",
            "claim_task",
            json!({"task_id": "#7"}),
            json!({"success": true}),
            claim_reads(by_ref(), claim_owned(Some(7))),
            &empty,
        ),
        (
            "claim beside a held claim",
            "claim_task",
            json!({"task_id": "#7"}),
            json!({"success": true}),
            claim_reads(by_ref(), claim_owned(Some(7))),
            &held,
        ),
        (
            "claim with a zero seq",
            "claim_task",
            json!({"task_id": "#7"}),
            json!({"success": true}),
            claim_reads(claim_owned(Some(0)), claim_owned(Some(0))),
            &empty,
        ),
        (
            "claim ref not found",
            "claim_task",
            json!({"task_id": "#7"}),
            json!({"success": true}),
            claim_reads(observer_reads::Read::Missing, claim_owned(Some(7))),
            &empty,
        ),
        (
            "claim ref store raised",
            "claim_task",
            json!({"task_id": "#7"}),
            json!({"success": true}),
            claim_reads(observer_reads::Read::Unavailable, claim_owned(Some(7))),
            &empty,
        ),
        (
            "claim without a ref",
            "claim_task",
            json!({}),
            json!({"success": true}),
            claim_reads(by_ref(), claim_owned(Some(7))),
            &empty,
        ),
        (
            "create with claim",
            "create_task",
            json!({"claim": true}),
            json!({"result": {"id": CLAIM_TASK}}),
            claim_reads(by_ref(), claim_owned(None)),
            &empty,
        ),
        (
            // The created task sits outside the event's project, so the re-read within it
            // finds none (storage/tasks/_read.py:38-48) and the claim is released (:263-271).
            "create in another project",
            "create_task",
            json!({"claim": true}),
            json!({"result": {"id": CLAIM_TASK}}),
            claim_reads(by_ref(), observer_reads::Read::Missing),
            &empty,
        ),
        (
            "create without claim",
            "create_task",
            json!({"claim": false}),
            json!({"result": {"id": CLAIM_TASK}}),
            claim_reads(by_ref(), claim_owned(None)),
            &empty,
        ),
        (
            "create without an id",
            "create_task",
            json!({"claim": true}),
            json!({"result": {}}),
            claim_reads(by_ref(), claim_owned(None)),
            &empty,
        ),
        (
            "update to in progress",
            "update_task",
            json!({"task_id": "#7", "status": "in_progress"}),
            json!({"success": true}),
            claim_reads(by_ref(), claim_owned(Some(7))),
            &empty,
        ),
        (
            "update to another status",
            "update_task",
            json!({"task_id": "#7", "status": "open"}),
            json!({"success": true}),
            claim_reads(by_ref(), claim_owned(Some(7))),
            &empty,
        ),
        (
            "update ref store raised",
            "update_task",
            json!({"task_id": "#7", "status": "in_progress"}),
            json!({"success": true}),
            claim_reads(observer_reads::Read::Unavailable, claim_owned(Some(7))),
            &empty,
        ),
    ];
    let mut observed: Vec<ClaimRow> = Vec::new();
    for (label, tool, arguments, output, reads, variables) in rows {
        let (result, calls) =
            claim_observe(reads, &claim_event(tool, arguments, output), variables).await;
        observed.push((label, result, calls));
    }
    let expected: Vec<ClaimRow> = vec![
        ("claim by ref", claim_added("#7"), claim_calls()),
        (
            "claim beside a held claim",
            claim_observed(refreshed(json!({
                "task_claimed": true,
                "claimed_tasks": {CLAIM_HELD: "#3", CLAIM_TASK: "#7"},
                "active_task_id": CLAIM_TASK,
            }))),
            vec![
                claim_by_ref_call(),
                claim_reread_call(),
                claimed_task_call(CLAIM_HELD),
                claimed_task_call(CLAIM_TASK),
                claim_link_call(),
            ],
        ),
        (
            "claim with a zero seq",
            claim_added(CLAIM_TASK),
            claim_calls(),
        ),
        (
            "claim ref not found",
            ObserverResult::Unchanged,
            vec![claim_by_ref_call()],
        ),
        (
            "claim ref store raised",
            ObserverResult::Unchanged,
            vec![claim_by_ref_call()],
        ),
        ("claim without a ref", ObserverResult::Unchanged, vec![]),
        (
            "create with claim",
            claim_added(CLAIM_TASK),
            vec![claim_reread_call(), claimed_task_call(CLAIM_TASK)],
        ),
        (
            "create in another project",
            claim_observed(refreshed(json!({
                "task_claimed": false,
                "claimed_tasks": {},
                "active_task_id": null,
                "task_has_commits": false,
            }))),
            vec![claim_reread_call()],
        ),
        ("create without claim", ObserverResult::Unchanged, vec![]),
        ("create without an id", ObserverResult::Unchanged, vec![]),
        (
            "update to in progress",
            claim_added("#7"),
            vec![
                claim_by_ref_call(),
                claim_reread_call(),
                claimed_task_call(CLAIM_TASK),
            ],
        ),
        (
            "update to another status",
            ObserverResult::Unchanged,
            vec![],
        ),
        (
            "update ref store raised",
            ObserverResult::Unchanged,
            vec![claim_by_ref_call()],
        ),
    ];
    assert_eq!(observed, expected);
}

// A lost claim: the task the tool named is gone or another session's when re-read by id
// (observers.py:263-271). The claim is released and the id still observed. A store raise on
// that read (:264, a psycopg error is not caught) writes nothing, and the id it already
// observed (:256) still reaches the persistence fence, so it reads as an empty observed claim.
#[tokio::test]
async fn task_claim_releases_a_lost_claim() {
    let held = red9c_vars(json!({
        "_found_work_gate_armed_at": "2026-01-01T00:00:00+00:00",
        "claimed_tasks": {CLAIM_TASK: "#7", CLAIM_HELD: "#3"},
        "task_claimed": true,
        "active_task_id": CLAIM_TASK,
    }));
    let sole = red9c_vars(json!({
        "claimed_tasks": {CLAIM_TASK: "#7"},
        "task_claimed": true,
        "active_task_id": CLAIM_TASK,
    }));
    let other = uuid::Uuid::from_u128(504).to_string();
    let owner = observer_reads::FIXTURE_SESSION.to_string();
    let rows = vec![
        (
            "another session's task",
            observer_reads::Read::Available(claim_row(Some(7), Some(&other), false)),
            &held,
        ),
        ("the task is gone", observer_reads::Read::Missing, &sole),
        (
            "a closed task still owned",
            observer_reads::Read::Available(claim_row(Some(7), Some(&owner), true)),
            &held,
        ),
        (
            "the task read raised",
            observer_reads::Read::Unavailable,
            &held,
        ),
    ];
    let mut observed: Vec<ClaimRow> = Vec::new();
    for (label, by_id, variables) in rows {
        let event = claim_event("claim_task", json!({"task_id": "#7"}), json!({}));
        let (result, calls) =
            claim_observe(claim_reads(claim_owned(Some(7)), by_id), &event, variables).await;
        observed.push((label, result, calls));
    }
    let read = || vec![claim_by_ref_call(), claim_reread_call()];
    let expected: Vec<ClaimRow> = vec![
        (
            "another session's task",
            claim_observed(refreshed(json!({
                "task_claimed": true,
                "claimed_tasks": {CLAIM_HELD: "#3"},
                "active_task_id": null,
            }))),
            [read(), vec![claimed_task_call(CLAIM_HELD)]].concat(),
        ),
        (
            "the task is gone",
            claim_observed(refreshed(json!({
                "task_claimed": false,
                "claimed_tasks": {},
                "active_task_id": null,
                "task_has_commits": false,
            }))),
            read(),
        ),
        (
            "a closed task still owned",
            claim_observed(refreshed(json!({
                "task_claimed": true,
                "claimed_tasks": {CLAIM_TASK: "#7", CLAIM_HELD: "#3"},
                "active_task_id": CLAIM_TASK,
            }))),
            vec![
                claim_by_ref_call(),
                claim_reread_call(),
                claimed_task_call(CLAIM_TASK),
                claimed_task_call(CLAIM_HELD),
                claim_link_call(),
            ],
        ),
        ("the task read raised", claim_observed(json!({})), read()),
    ];
    assert_eq!(observed, expected);
}

// The worked-on link after a claim_task (observers.py:282-289): a raise is logged and the
// claim stands. Its ValueError re-raise (:286-287) is unreachable for the fixed "worked_on"
// action, which link_task refuses only when invalid (storage/session_tasks.py:153).
#[tokio::test]
async fn task_claim_link_failure_keeps_the_claim() {
    let reads = observer_reads::ScriptedReads {
        link: observer_reads::Read::Unavailable,
        ..claim_reads(claim_owned(Some(7)), claim_owned(Some(7)))
    };
    let event = claim_event("claim_task", json!({"task_id": "#7"}), json!({}));
    let observed = claim_observe(reads, &event, &Map::new()).await;
    assert_eq!(observed, (claim_added("#7"), claim_calls()));
}

// Born passing: an error output returns before any read (observers.py:189-194).
#[tokio::test]
async fn task_claim_error_outputs_return() {
    let mut observed = Vec::new();
    for tool in ["claim_task", "create_task", "update_task"] {
        for output in [
            json!({"error": "fixture failure"}),
            json!({"status": "error"}),
            json!({"result": {"error": "fixture failure"}}),
        ] {
            let event = claim_event(
                tool,
                json!({"task_id": "#7", "claim": true, "status": "in_progress"}),
                output.clone(),
            );
            let reads = claim_reads(claim_owned(Some(7)), claim_owned(Some(7)));
            let (result, calls) = claim_observe(reads, &event, &Map::new()).await;
            observed.push((tool, output, result, calls));
        }
    }
    assert!(
        observed
            .iter()
            .all(|(_, _, result, calls)| *result == ObserverResult::Unchanged && calls.is_empty()),
        "{observed:?}"
    );
}

// Born passing: another server, another tool, or no event data observes nothing
// (observers.py:128-136).
#[tokio::test]
async fn task_claim_born_passing_controls() {
    let mut other_server = claim_event("claim_task", json!({"task_id": "#7"}), json!({}));
    other_server
        .data
        .insert("mcp_server".into(), json!("fixture-server"));
    let other_tool = claim_event("list_tasks", json!({"task_id": "#7"}), json!({}));
    let mut no_data = claim_event("claim_task", json!({"task_id": "#7"}), json!({}));
    no_data.data = Map::new();
    let mut observed = Vec::new();
    for (label, event) in [
        ("another server", other_server),
        ("another tool", other_tool),
        ("no event data", no_data),
    ] {
        let reads = claim_reads(claim_owned(Some(7)), claim_owned(Some(7)));
        let (result, calls) = claim_observe(reads, &event, &Map::new()).await;
        observed.push((label, result, calls));
    }
    assert!(
        observed
            .iter()
            .all(|(_, result, calls)| *result == ObserverResult::Unchanged && calls.is_empty()),
        "{observed:?}"
    );
}

fn close_event(
    arguments: serde_json::Value,
    output: serde_json::Value,
) -> gobby_workflows::event::HookEvent {
    claim_event("close_task", arguments, output)
}

/// The claims held when a close names one: the closed task and another, the closed one
/// active, the gate already armed.
fn close_held() -> Map<String, serde_json::Value> {
    red9c_vars(json!({
        "_found_work_gate_armed_at": "2026-01-01T00:00:00+00:00",
        "claimed_tasks": {CLAIM_TASK: "#7", CLAIM_HELD: "#3"},
        "task_claimed": true,
        "active_task_id": CLAIM_TASK,
    }))
}

/// `remove_claimed_task` of the closed task from `close_held` with no ledgers held
/// (task_claim_state.py:279-296): `task_edited_files` is written even when not held. The
/// refresh follows (observers.py:170).
fn close_removed() -> serde_json::Value {
    refreshed(json!({
        "task_claimed": true,
        "claimed_tasks": {CLAIM_HELD: "#3"},
        "active_task_id": null,
        "task_edited_files": {},
    }))
}

fn close_changed(delta: serde_json::Value) -> ObserverResult {
    ObserverResult::Changed(delta.as_object().cloned().expect("fixture object"))
}

fn close_root_call(raw: &str) -> observer_reads::ReadCall {
    observer_reads::ReadCall::CheckoutRoot { raw: raw.into() }
}

// The close arm (observers.py:140-184): a successful close arms the gate and removes the
// closed claim, found among the held refs or else through the store, with its edit ledgers.
// A close observes no claim id.
#[tokio::test]
async fn task_claim_close_removes_the_closed_claim() {
    let held = close_held();
    let mut unarmed = close_held();
    unarmed.remove("_found_work_gate_armed_at");
    let other = red9c_vars(json!({
        "_found_work_gate_armed_at": "2026-01-01T00:00:00+00:00",
        "claimed_tasks": {CLAIM_HELD: "#3"},
        "task_claimed": true,
        "active_task_id": CLAIM_HELD,
    }));
    let last = red9c_vars(json!({
        "_found_work_gate_armed_at": "2026-01-01T00:00:00+00:00",
        "claimed_tasks": {CLAIM_TASK: "#7"},
        "task_claimed": true,
        "active_task_id": CLAIM_TASK,
    }));
    let mut ledgers = close_held();
    ledgers.extend(red9c_vars(json!({
        "task_edited_files": {
            CLAIM_TASK: ["x.rs"],
            CLAIM_HELD: ["b.rs", "b.rs", "a.rs"],
            "fixture-task-other": "not a list",
        },
        "task_edited_file_checkouts": {
            CLAIM_TASK: {"/fixture/repo": ["x.rs"]},
            CLAIM_HELD: {
                "/fixture/repo": ["src/./a.rs", "../out.rs", "/abs.rs", "a\\b.rs", "src//a.rs"],
                "relative": ["c.rs"],
                "~/fixture-root": ["d.rs"],
            },
            "fixture-task-other": "not a dict",
        },
        "task_edited_file_times": {CLAIM_TASK: {"x.rs": 1.0}, CLAIM_HELD: {"a.rs": 2.0}},
        "task_live_edit_starts": "not a dict",
    })));
    let resolving = || observer_reads::ScriptedReads {
        roots: [
            ("relative".to_string(), observer_reads::Read::Missing),
            (
                "~/fixture-root".to_string(),
                observer_reads::Read::Available("/fixture/home/fixture-root".into()),
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let closed = || json!({"closed": true});
    let rows: Vec<CloseCase<'_>> = vec![
        (
            "close by held ref",
            json!({"task_id": "#7"}),
            closed(),
            Default::default(),
            &held,
        ),
        (
            "close the last remaining claim",
            json!({"task_id": "#7"}),
            closed(),
            Default::default(),
            &last,
        ),
        (
            "close by bare seq",
            json!({"task_id": "7"}),
            closed(),
            Default::default(),
            &held,
        ),
        (
            "close by held id",
            json!({"task_id": CLAIM_TASK}),
            closed(),
            Default::default(),
            &held,
        ),
        (
            "close inside the result",
            json!({"task_id": "#7"}),
            json!({"result": {"closed": true}}),
            Default::default(),
            &held,
        ),
        (
            "close arms the gate",
            json!({"task_id": "#7"}),
            closed(),
            Default::default(),
            &unarmed,
        ),
        (
            "close resolved by the store",
            json!({"task_id": "#7"}),
            closed(),
            claim_reads(claim_owned(Some(7)), observer_reads::Read::Missing),
            &other,
        ),
        (
            "close ref not found",
            json!({"task_id": "#7"}),
            closed(),
            claim_reads(observer_reads::Read::Missing, observer_reads::Read::Missing),
            &other,
        ),
        (
            "close ref store raised",
            json!({"task_id": "#7"}),
            closed(),
            claim_reads(
                observer_reads::Read::Unavailable,
                observer_reads::Read::Missing,
            ),
            &other,
        ),
        (
            "close without a ref",
            json!({}),
            closed(),
            Default::default(),
            &unarmed,
        ),
        (
            "close not confirmed",
            json!({"task_id": "#7"}),
            json!({"closed": false}),
            Default::default(),
            &unarmed,
        ),
        (
            "close with edit ledgers",
            json!({"task_id": "#7"}),
            closed(),
            resolving(),
            &ledgers,
        ),
        (
            "close root resolve raised",
            json!({"task_id": "#7"}),
            closed(),
            observer_reads::ScriptedReads {
                roots: [(
                    "/fixture/repo".to_string(),
                    observer_reads::Read::Unavailable,
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            &ledgers,
        ),
    ];
    let mut observed: Vec<ClaimRow> = Vec::new();
    for (label, arguments, output, reads, variables) in rows {
        let (result, calls) =
            claim_observe(reads, &close_event(arguments, output), variables).await;
        observed.push((label, result, calls));
    }
    let mut armed_removed = close_removed();
    armed_removed["_found_work_gate_armed_at"] = json!(CLAIM_ARMED);
    // The refresh reads the claim that stays.
    let other_read = || vec![claimed_task_call(CLAIM_HELD)];
    let expected: Vec<ClaimRow> = vec![
        (
            "close by held ref",
            close_changed(close_removed()),
            other_read(),
        ),
        (
            // No claim remains, so task_has_commits is written false (task_claim_state.py:
            // 269-275).
            "close the last remaining claim",
            close_changed(refreshed(json!({
                "task_claimed": false,
                "claimed_tasks": {},
                "active_task_id": null,
                "task_has_commits": false,
                "task_edited_files": {},
            }))),
            vec![],
        ),
        (
            "close by bare seq",
            close_changed(close_removed()),
            other_read(),
        ),
        (
            "close by held id",
            close_changed(close_removed()),
            other_read(),
        ),
        (
            "close inside the result",
            close_changed(close_removed()),
            other_read(),
        ),
        (
            "close arms the gate",
            close_changed(armed_removed),
            other_read(),
        ),
        (
            "close resolved by the store",
            close_changed(refreshed(json!({
                "task_claimed": true,
                "claimed_tasks": {CLAIM_HELD: "#3"},
                "active_task_id": CLAIM_HELD,
                "task_edited_files": {},
            }))),
            vec![claim_by_ref_call(), claimed_task_call(CLAIM_HELD)],
        ),
        (
            "close ref not found",
            ObserverResult::Unchanged,
            vec![claim_by_ref_call()],
        ),
        (
            "close ref store raised",
            ObserverResult::Unchanged,
            vec![claim_by_ref_call()],
        ),
        (
            "close without a ref",
            close_changed(json!({"_found_work_gate_armed_at": CLAIM_ARMED})),
            vec![],
        ),
        ("close not confirmed", ObserverResult::Unchanged, vec![]),
        (
            "close with edit ledgers",
            close_changed(refreshed(json!({
                "task_claimed": true,
                "claimed_tasks": {CLAIM_HELD: "#3"},
                "active_task_id": null,
                "task_edited_files": {CLAIM_HELD: ["a.rs", "b.rs"]},
                "task_edited_file_checkouts": {
                    CLAIM_HELD: {
                        "/fixture/repo": ["a/b.rs", "src/a.rs"],
                        "/fixture/home/fixture-root": ["d.rs"],
                    },
                },
                "task_edited_file_times": {CLAIM_HELD: {"a.rs": 2.0}},
                "task_live_edit_starts": {},
            }))),
            vec![
                close_root_call("/fixture/repo"),
                close_root_call("/fixture/repo"),
                close_root_call("relative"),
                close_root_call("~/fixture-root"),
                claimed_task_call(CLAIM_HELD),
            ],
        ),
        (
            "close root resolve raised",
            ObserverResult::Failed,
            vec![close_root_call("/fixture/repo")],
        ),
    ];
    assert_eq!(observed, expected);
}

// Observer pair: the claimed-task extra-skill refresh (claimed_task_extra_skills.py:36-106,
// :127-142). Each claim change rebuilds four variables from the stored rows of every task then
// claimed, in claim order. The skill a task needing TDD adds is the one the host declares;
// Python hardcodes it (:33). These tables drive it by an update to another status, which
// refreshes and assigns nothing else (observers.py:230-235).

const REFRESH_TDD: &str = "fixture-tdd";

/// A refresh table case: label, declared TDD skill, held unresolvable skills, claimed tasks and
/// the four refreshed values.
type RefreshCase = (
    &'static str,
    Option<&'static str>,
    serde_json::Value,
    Vec<observer_reads::Read<observer_reads::TaskRow>>,
    serde_json::Value,
);

/// The four variables a refresh assigns, in Python's order.
fn refresh_values(
    extras: serde_json::Value,
    unresolvable: serde_json::Value,
    requires_tdd: bool,
    is_source_work: bool,
) -> serde_json::Value {
    json!({
        "claimed_task_extra_skills": extras,
        "unresolvable_claimed_task_extra_skills": unresolvable,
        "claimed_task_requires_tdd": requires_tdd,
        "claimed_task_is_source_work": is_source_work,
    })
}

fn refresh_row(row: observer_reads::TaskRow) -> Vec<observer_reads::Read<observer_reads::TaskRow>> {
    vec![observer_reads::Read::Available(row)]
}

fn refresh_labels(labels: serde_json::Value) -> observer_reads::TaskRow {
    observer_reads::TaskRow {
        labels: Some(labels),
        ..Default::default()
    }
}

fn refresh_skills(skills: serde_json::Value) -> observer_reads::TaskRow {
    observer_reads::TaskRow {
        additional_skills: Some(skills),
        ..Default::default()
    }
}

fn refresh_criteria(criteria: &str) -> observer_reads::TaskRow {
    observer_reads::TaskRow {
        validation_criteria: Some(criteria.into()),
        ..Default::default()
    }
}

/// Run each case with its tasks claimed in order and collect the observed and expected rows.
async fn refresh_table(cases: Vec<RefreshCase>) -> (Vec<ClaimRow>, Vec<ClaimRow>) {
    let mut observed: Vec<ClaimRow> = Vec::new();
    let mut expected: Vec<ClaimRow> = Vec::new();
    for (label, declared, unresolvable, tasks, values) in cases {
        let ids: Vec<String> = (0..tasks.len())
            .map(|index| format!("fixture-task-{index}"))
            .collect();
        let claimed: Map<String, serde_json::Value> =
            ids.iter().map(|id| (id.clone(), json!("#1"))).collect();
        let held = red9c_vars(json!({
            "claimed_tasks": claimed,
            "unresolvable_claimed_task_extra_skills": unresolvable,
        }));
        let reads = observer_reads::ScriptedReads {
            tdd_skill: declared.map(String::from),
            tasks: ids.iter().cloned().zip(tasks).collect(),
            ..Default::default()
        };
        let event = claim_event(
            "update_task",
            json!({"task_id": "#7", "status": "open"}),
            json!({"success": true}),
        );
        let (result, calls) = claim_observe(reads, &event, &held).await;
        observed.push((label, result, calls));
        expected.push((
            label,
            close_changed(values),
            ids.iter().map(|id| claimed_task_call(id)).collect(),
        ));
    }
    (observed, expected)
}

// Extras keep first-seen order over the claims: a task's own skills, stripped, then the declared
// TDD skill when that task needs it (:65-86). A value that is not a list lists nothing, and an
// item that is not text is dropped (:145-148).
#[tokio::test]
async fn extra_skills_keep_claim_order_once() {
    let tdd = Some(REFRESH_TDD);
    let (observed, expected) = refresh_table(vec![
        (
            "a task's skills, then its TDD skill, then the next task's",
            tdd,
            json!([]),
            vec![
                observer_reads::Read::Available(observer_reads::TaskRow {
                    labels: Some(json!(["tdd:required"])),
                    ..refresh_skills(json!([
                        "  skill-b ",
                        "skill-a",
                        "skill-b",
                        7,
                        "",
                        "  ",
                        null
                    ]))
                }),
                observer_reads::Read::Available(refresh_skills(json!(["skill-c", "skill-a"]))),
            ],
            refresh_values(
                json!(["skill-b", "skill-a", REFRESH_TDD, "skill-c"]),
                json!([]),
                true,
                false,
            ),
        ),
        (
            "the TDD skill keeps its first place",
            tdd,
            json!([]),
            vec![
                observer_reads::Read::Available(refresh_labels(json!([" tdd:required "]))),
                observer_reads::Read::Available(refresh_skills(json!(["skill-a", REFRESH_TDD]))),
            ],
            refresh_values(json!([REFRESH_TDD, "skill-a"]), json!([]), true, false),
        ),
        (
            "Python's whitespace is stripped",
            tdd,
            json!([]),
            refresh_row(refresh_skills(json!(["\u{1f}skill-a\u{1f}", "\u{1f}"]))),
            refresh_values(json!(["skill-a"]), json!([]), false, false),
        ),
        (
            "neither value a list",
            tdd,
            json!([]),
            refresh_row(observer_reads::TaskRow {
                labels: Some(json!("tdd:required")),
                ..refresh_skills(json!("skill-a"))
            }),
            refresh_values(json!([]), json!([]), false, false),
        ),
    ])
    .await;
    assert_eq!(observed, expected);
}

// What makes a claimed task need TDD (:36-51): the label, the declared skill listed or named in
// the criteria, or one of three phrases there, in any case and by whole words.
#[tokio::test]
async fn extra_skills_select_tdd_from_the_task() {
    let required = [
        ("label", refresh_labels(json!(["other", "tdd:required"]))),
        ("listed", refresh_skills(json!([REFRESH_TDD]))),
        ("named", refresh_criteria("Follow FIXTURE-TDD.")),
        ("evidence", refresh_criteria("Record TDD Evidence")),
        (
            "three words",
            refresh_criteria("Red, then green; refactor last"),
        ),
        (
            "failing test first",
            refresh_criteria("A Failing Test lands before implementation"),
        ),
    ];
    let not_required = [
        ("another label", refresh_labels(json!(["tdd"]))),
        ("two words", refresh_criteria("red then green")),
        ("inside a word", refresh_criteria("bored green refactor")),
        (
            "joined by an underscore",
            refresh_criteria("red_ green refactor"),
        ),
        ("failing test alone", refresh_criteria("a failing test")),
    ];
    let case = |(label, row): (&'static str, observer_reads::TaskRow), extras, needs_tdd| {
        (
            label,
            Some(REFRESH_TDD),
            json!([]),
            refresh_row(row),
            refresh_values(extras, json!([]), needs_tdd, false),
        )
    };
    let (observed, expected) = refresh_table(
        required
            .into_iter()
            .map(|row| case(row, json!([REFRESH_TDD]), true))
            .chain(
                not_required
                    .into_iter()
                    .map(|row| case(row, json!([]), false)),
            )
            .collect(),
    )
    .await;
    assert_eq!(observed, expected);
}

// With no TDD skill declared the label and the phrases still mark the task, nothing is added to
// the extras, and a listed or named skill selects nothing. Python always has a name (:33).
#[tokio::test]
async fn extra_skills_without_a_declared_tdd_skill() {
    let (observed, expected) = refresh_table(vec![
        (
            "label",
            None,
            json!([]),
            refresh_row(refresh_labels(json!(["tdd:required"]))),
            refresh_values(json!([]), json!([]), true, false),
        ),
        (
            "evidence",
            None,
            json!([]),
            refresh_row(refresh_criteria("Record TDD Evidence")),
            refresh_values(json!([]), json!([]), true, false),
        ),
        (
            "listed",
            None,
            json!([]),
            refresh_row(refresh_skills(json!([REFRESH_TDD]))),
            refresh_values(json!([REFRESH_TDD]), json!([]), false, false),
        ),
        (
            "named",
            None,
            json!([]),
            refresh_row(refresh_criteria("Follow fixture-tdd.")),
            refresh_values(json!([]), json!([]), false, false),
        ),
    ])
    .await;
    assert_eq!(observed, expected);
}

// Held unresolvable skills come first and stay only while still an extra; an extra that is not
// an instruction identity can never load, so it joins them (:88-93).
#[tokio::test]
async fn extra_skills_carry_the_unresolvable_ones() {
    let (observed, expected) = refresh_table(vec![
        (
            "held and malformed",
            Some(REFRESH_TDD),
            json!(["Bad Name", "gone-skill", " skill-a ", 7]),
            refresh_row(refresh_skills(json!([
                "skill-a",
                "skill-b:notes.md",
                "Bad Name",
                "skill-b:references/ok.md",
            ]))),
            refresh_values(
                json!([
                    "skill-a",
                    "skill-b:notes.md",
                    "Bad Name",
                    "skill-b:references/ok.md",
                ]),
                json!(["Bad Name", "skill-a", "skill-b:notes.md"]),
                false,
                false,
            ),
        ),
        (
            "held value not a list",
            Some(REFRESH_TDD),
            json!("skill-a"),
            refresh_row(refresh_skills(json!(["skill-a", "Bad Name"]))),
            refresh_values(
                json!(["skill-a", "Bad Name"]),
                json!(["Bad Name"]),
                false,
                false,
            ),
        ),
        (
            "declared name malformed",
            Some("Fixture TDD"),
            json!([]),
            refresh_row(refresh_labels(json!(["tdd:required"]))),
            refresh_values(json!(["Fixture TDD"]), json!(["Fixture TDD"]), true, false),
        ),
    ])
    .await;
    assert_eq!(observed, expected);
}

// A claimed code, refactor or test task is source work (:32, :74-76). A task that is gone or
// whose read raised is skipped and the others still count (:66-68, :127-142).
#[tokio::test]
async fn extra_skills_mark_source_work_and_skip_unread_tasks() {
    let mut cases: Vec<RefreshCase> = [
        ("code", Some("code"), true),
        ("refactor", Some("refactor"), true),
        ("test", Some("test"), true),
        ("padded and capitalized", Some(" Code "), true),
        ("docs", Some("docs"), false),
        ("no category", None, false),
    ]
    .into_iter()
    .map(|(label, category, is_source_work)| {
        (
            label,
            Some(REFRESH_TDD),
            json!([]),
            refresh_row(observer_reads::TaskRow {
                category: category.map(String::from),
                ..Default::default()
            }),
            refresh_values(json!([]), json!([]), false, is_source_work),
        )
    })
    .collect();
    cases.push((
        "gone and unreadable tasks",
        Some(REFRESH_TDD),
        json!([]),
        vec![
            observer_reads::Read::Missing,
            observer_reads::Read::Unavailable,
            observer_reads::Read::Available(observer_reads::TaskRow {
                category: Some("code".into()),
                ..refresh_skills(json!(["skill-a"]))
            }),
        ],
        refresh_values(json!(["skill-a"]), json!([]), false, true),
    ));
    let (observed, expected) = refresh_table(cases).await;
    assert_eq!(observed, expected);
}

// The refresh on an update needs only a truthy `claimed_tasks` and any status but in_progress,
// an absent one included (observers.py:230-235). A truthy value that is not a mapping claims
// nothing, so nothing is read (claimed_task_extra_skills.py:64).
#[tokio::test]
async fn extra_skills_refresh_on_an_update_without_a_status() {
    let mut observed: Vec<ClaimRow> = Vec::new();
    for (label, claimed) in [
        ("held claim", json!({CLAIM_HELD: "#3"})),
        ("not a mapping", json!([CLAIM_HELD])),
    ] {
        let reads = observer_reads::ScriptedReads {
            tasks: [(
                CLAIM_HELD.to_string(),
                observer_reads::Read::Available(refresh_skills(json!(["skill-a"]))),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let event = claim_event("update_task", json!({"task_id": "#3"}), json!({}));
        let held = red9c_vars(json!({"claimed_tasks": claimed}));
        let (result, calls) = claim_observe(reads, &event, &held).await;
        observed.push((label, result, calls));
    }
    let expected: Vec<ClaimRow> = vec![
        (
            "held claim",
            close_changed(refresh_values(json!(["skill-a"]), json!([]), false, false)),
            vec![claimed_task_call(CLAIM_HELD)],
        ),
        (
            "not a mapping",
            close_changed(refresh_values(json!([]), json!([]), false, false)),
            vec![],
        ),
    ];
    assert_eq!(observed, expected);
}

// The reconcile refreshes last (observers.py:388) and, like its other keys, assigns only the
// values that differ from the held ones (workflows/hooks.py:838-842).
#[tokio::test]
async fn claimed_tasks_refresh_assigns_changed_extras() {
    let mut observed: Vec<ClaimedRow> = Vec::new();
    let mut expected: Vec<ClaimedRow> = Vec::new();
    for (label, held_extras, written) in [
        (
            "stale extras",
            refresh_values(json!(["skill-old"]), json!([]), false, false),
            json!({
                "claimed_task_extra_skills": ["skill-a"],
                "claimed_task_is_source_work": true,
            }),
        ),
        (
            "current extras",
            refresh_values(json!(["skill-a"]), json!([]), false, true),
            json!({}),
        ),
    ] {
        let mut held = claimed_held(json!({
            "claimed_tasks": {"fixture-task-own": "#1"},
            "task_claimed": true,
        }));
        held.extend(red9c_vars(held_extras));
        let own = observer_reads::TaskRow {
            additional_skills: Some(json!(["skill-a"])),
            category: Some("code".into()),
            ..claimed_task("fixture-task-own", Some(&claimed_owner()), false)
        };
        let (result, calls) = claimed_reconcile(claimed_reads(vec![own]), &held).await;
        observed.push((label.into(), result, calls));
        expected.push((
            label.into(),
            claimed_result(written),
            vec![
                observer_reads::ReadCall::TaskLinks,
                claimed_task_call("fixture-task-own"),
                claimed_task_call("fixture-task-own"),
            ],
        ));
    }
    assert_eq!(observed, expected);
}

// Born passing: an update that reports an error returns before the refresh (observers.py:
// 189-194), and an update to in_progress whose ref does not resolve returns without one
// (:236-252), so neither refreshes a held claim.
#[tokio::test]
async fn extra_skills_born_passing_controls() {
    let held = red9c_vars(json!({"claimed_tasks": {CLAIM_HELD: "#3"}}));
    let mut observed: Vec<ClaimRow> = Vec::new();
    for (label, status, output) in [
        ("error output", "open", json!({"error": "fixture failure"})),
        ("unresolved ref", "in_progress", json!({"success": true})),
    ] {
        let event = claim_event(
            "update_task",
            json!({"task_id": "#7", "status": status}),
            output,
        );
        let (result, calls) = claim_observe(Default::default(), &event, &held).await;
        observed.push((label, result, calls));
    }
    let expected: Vec<ClaimRow> = vec![
        ("error output", ObserverResult::Unchanged, vec![]),
        (
            "unresolved ref",
            ObserverResult::Unchanged,
            vec![claim_by_ref_call()],
        ),
    ];
    assert_eq!(observed, expected);
}

/// The arm a close writes from an unarmed start (observers.py:145), carried by a raise after it.
fn failed_after_arm() -> ObserverResult {
    ObserverResult::FailedAfter(red9c_vars(
        json!({"_found_work_gate_armed_at": CLAIM_ARMED}),
    ))
}

// A close that raises after arming the gate (observers.py:145) keeps the arm: the dispatch keeps
// in-place writes (observer_dispatch.py:71-89) and hooks.py:687-700 persists them. The raise
// sites are :148, `arguments.get` on a truthy non-mapping `arguments`, and :168,
// `remove_claimed_task` when a checkout root raises; `variables.update` at :169 never runs, so
// none of the remove merge is kept.
#[tokio::test]
async fn task_claim_failed_close_keeps_the_arm() {
    let mut unarmed = close_held();
    unarmed.remove("_found_work_gate_armed_at");
    let mut unarmed_ledgers = unarmed.clone();
    unarmed_ledgers.extend(red9c_vars(json!({
        "task_edited_files": {CLAIM_TASK: ["x.rs"]},
        "task_edited_file_checkouts": {CLAIM_TASK: {"/fixture/repo": ["x.rs"]}},
    })));
    let rows: Vec<CloseCase<'_>> = vec![
        (
            "arguments not a mapping",
            json!("fixture-not-a-mapping"),
            json!({"closed": true}),
            Default::default(),
            &unarmed,
        ),
        (
            "checkout root raised",
            json!({"task_id": "#7"}),
            json!({"closed": true}),
            observer_reads::ScriptedReads {
                roots: [(
                    "/fixture/repo".to_string(),
                    observer_reads::Read::Unavailable,
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            &unarmed_ledgers,
        ),
    ];
    let mut observed: Vec<ClaimRow> = Vec::new();
    for (label, arguments, output, reads, variables) in rows {
        let (result, calls) =
            claim_observe(reads, &close_event(arguments, output), variables).await;
        observed.push((label, result, calls));
    }
    let expected: Vec<ClaimRow> = vec![
        ("arguments not a mapping", failed_after_arm(), vec![]),
        (
            "checkout root raised",
            failed_after_arm(),
            vec![close_root_call("/fixture/repo")],
        ),
    ];
    assert_eq!(observed, expected);
}

// Born passing: a raise before the arm (:141, `tool_input.get` on a truthy non-mapping), a close
// that is not confirmed, and a raise with the arm already held write nothing, so they stay plain
// `Failed` or `Unchanged`.
#[tokio::test]
async fn task_claim_failed_close_born_passing_controls() {
    let mut unarmed = close_held();
    unarmed.remove("_found_work_gate_armed_at");
    let held = close_held();
    let mut tool_input_not_a_mapping = close_event(json!({}), json!({"closed": true}));
    tool_input_not_a_mapping
        .data
        .insert("tool_input".into(), json!("fixture-not-a-mapping"));
    let cases = [
        (
            "tool_input not a mapping",
            tool_input_not_a_mapping,
            &unarmed,
        ),
        (
            "close not confirmed",
            close_event(json!("fixture-not-a-mapping"), json!({"closed": false})),
            &unarmed,
        ),
        (
            "arm already held",
            close_event(json!("fixture-not-a-mapping"), json!({"closed": true})),
            &held,
        ),
    ];
    let mut observed: Vec<ClaimRow> = Vec::new();
    for (label, event, variables) in cases {
        let (result, calls) = claim_observe(Default::default(), &event, variables).await;
        observed.push((label, result, calls));
    }
    let expected: Vec<ClaimRow> = vec![
        ("tool_input not a mapping", ObserverResult::Failed, vec![]),
        ("close not confirmed", ObserverResult::Unchanged, vec![]),
        ("arm already held", ObserverResult::Failed, vec![]),
    ];
    assert_eq!(observed, expected);
}

// An observer that raises after writing in place keeps those writes: the dispatch keeps them
// (observer_dispatch.py:71-89) and hooks.py:687-700 persists the post-observer diff. A later
// observer sees the write and it is among the eager changes.
#[tokio::test]
async fn lifecycle_keeps_a_failed_observer_delta() {
    let observers = Arc::new(ScriptedObservers::new([(
        Kind::Plan,
        ObserverResult::FailedAfter(red9c_vars(json!({"fixture_failed": "kept"}))),
    )]));
    let lifecycle = subject(observers.clone());
    let mut pass = ScriptedPass::default();
    let outcome = run_case(
        &lifecycle,
        &hook(HookEventType::AfterTool),
        &Map::new(),
        &mut pass,
    )
    .await
    .expect("ordinary failure continues");
    let seen_later = observers
        .reads()
        .iter()
        .find(|read| read.kind == Kind::TaskClaim)
        .and_then(|read| read.variables.get("fixture_failed").cloned());
    assert_eq!(
        (seen_later, outcome.eager_changes),
        (
            Some(json!("kept")),
            red9d_after_tool_reset(json!({
                "fixture_failed": "kept",
                "_gobby_feedback_survey_active": false,
            }))
        )
    );
}

/// One claim-id row: the label, the response decision, and the claim id the outcome carries.
type ClaimIdRow = (&'static str, HookDecision, Option<String>);

async fn claim_id_outcome(
    label: &'static str,
    claim: Option<ObserverResult>,
    gates: Vec<NoteGate>,
) -> ClaimIdRow {
    let observers = ScriptedObservers::new(claim.map(|result| (Kind::TaskClaim, result)));
    let lifecycle = subject(Arc::new(observers));
    let mut pass = ScriptedPass {
        gates,
        ..Default::default()
    };
    let outcome = run_case(
        &lifecycle,
        &hook(HookEventType::AfterTool),
        &Map::new(),
        &mut pass,
    )
    .await
    .expect("completed fixture observation");
    (
        label,
        outcome.response.decision,
        outcome.observed_claim_task_id,
    )
}

// The id the claim observer saw reaches the persistence fence (observers.py:256 sets
// `event.metadata["_observed_claim_task_id"]`; hooks.py:849 hands it to the merge) whatever the
// pass decides, and even when the observer assigned nothing.
#[tokio::test]
async fn lifecycle_reports_the_observed_claim_id() {
    let gate = NoteGate {
        name: "fixture-gate".into(),
        reason: "Fixture observation declined".into(),
    };
    let observed = vec![
        claim_id_outcome(
            "allowed",
            Some(claim_observed(json!({"fixture_claim": "observed"}))),
            vec![],
        )
        .await,
        claim_id_outcome(
            "blocked by a gate",
            Some(claim_observed(json!({"fixture_claim": "observed"}))),
            vec![gate],
        )
        .await,
        claim_id_outcome("nothing assigned", Some(claim_observed(json!({}))), vec![]).await,
    ];
    let expected: Vec<ClaimIdRow> = vec![
        ("allowed", HookDecision::Allow, Some(CLAIM_TASK.into())),
        (
            "blocked by a gate",
            HookDecision::Block,
            Some(CLAIM_TASK.into()),
        ),
        (
            "nothing assigned",
            HookDecision::Allow,
            Some(CLAIM_TASK.into()),
        ),
    ];
    assert_eq!(observed, expected);
}

// Born passing: with no claim observed (the observer unscripted, an ordinary change, or a
// failure after writes) the outcome carries no claim id.
#[tokio::test]
async fn lifecycle_observed_claim_id_born_passing_controls() {
    let observed = vec![
        claim_id_outcome("unscripted", None, vec![]).await,
        claim_id_outcome(
            "changed",
            Some(note("fixture_claim", json!("changed"))),
            vec![],
        )
        .await,
        claim_id_outcome(
            "failed after writes",
            Some(ObserverResult::FailedAfter(red9c_vars(
                json!({"fixture_claim": "kept"}),
            ))),
            vec![],
        )
        .await,
    ];
    let expected: Vec<ClaimIdRow> = vec![
        ("unscripted", HookDecision::Allow, None),
        ("changed", HookDecision::Allow, None),
        ("failed after writes", HookDecision::Allow, None),
    ];
    assert_eq!(observed, expected);
}

// Red 12a. The driver prepares one copy of the event before its observers, enforcement and
// pass read it (workflows/hooks.py:316-325, engine/core.py:259-278).
mod event_preparation {
    use super::*;
    use std::sync::Mutex;

    use driver_cases::{Admission, PassMode, PassRunner, Probe, input, note_row};
    use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
    use gobby_workflows::definitions::StoredRule;
    use gobby_workflows::engine::driver::{DriverInput, DriverOutcome, RuleDriver};
    use gobby_workflows::engine::pass::PassOutcome;
    use gobby_workflows::engine::tool_class::ToolClassPolicy;
    use gobby_workflows::event::{HookEvent, SessionSource};
    use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
    use lifecycle_fixtures::Observers;
    use lifecycle_rewrite::{EnforcementCall, RecordingEnforcement, Seams};
    use observer_reads::event;
    use serde_json::Value;
    use uuid::Uuid;

    const SESSION: Uuid = Uuid::from_u128(520);
    const MACHINE: Uuid = Uuid::from_u128(521);
    const SESSION_KEY: &str = "_platform_session_id";
    const BYPASS: &str = "_compact_turn_end_bypass_pending";

    /// Keeps each event an observer receives. It changes nothing.
    #[derive(Default)]
    struct SeenEvents(Mutex<Vec<HookEvent>>);

    impl SeenEvents {
        fn events(&self) -> Vec<HookEvent> {
            self.0.lock().expect("fixture events").clone()
        }
    }

    impl Observers for SeenEvents {
        fn observe<'a>(
            &'a self,
            _kind: Kind,
            event: &'a HookEvent,
            _variables: &'a Map<String, Value>,
            _session_id: Option<Uuid>,
        ) -> BoxFut<'a, ObserverResult> {
            self.0.lock().expect("fixture events").push(event.clone());
            Box::pin(async { ObserverResult::Unchanged })
        }
    }

    /// Every node read fails, so the event cannot be normalized.
    struct ClosedNode;

    impl NodeCheckoutBackend for ClosedNode {
        fn read(&mut self, _: Uuid, _: NodeRequest) -> Result<NodeReply, NodeReadError> {
            Err(NodeReadError::TransportClosed)
        }
    }

    async fn drive(
        rows: Vec<StoredRule>,
        seams: Seams,
        hook: &mut HookEvent,
        session_id: Option<Uuid>,
        checkout_origin: EpochScope,
    ) -> Result<DriverOutcome, DriverError> {
        let driver = driver_cases::subject(
            rows,
            Arc::new(Probe::default()),
            Arc::new(lifecycle_rewrite::subject(seams)),
        )
        .with_node_checkout(|| Box::new(ClosedNode));
        let classes = ToolClassPolicy::default();
        let mut admission = Admission(0);
        driver
            .evaluate(DriverInput {
                checkout_origin,
                ..input(hook, session_id, &classes, &mut admission)
            })
            .await
    }

    /// The event the first observer receives for one before-tool hook.
    async fn observed(mut hook: HookEvent, session_id: Option<Uuid>) -> HookEvent {
        let seen = Arc::new(SeenEvents::default());
        let seams = Seams {
            observers: seen.clone(),
            ..Seams::default()
        };
        drive(Vec::new(), seams, &mut hook, session_id, EpochScope::Local)
            .await
            .expect("completed fixture event");
        seen.events().remove(0)
    }

    fn tool(data: Value) -> HookEvent {
        event(HookEventType::BeforeTool, SessionSource::Claude, data)
    }

    #[tokio::test]
    async fn driver_fills_cwd_and_project_path_before_observers() {
        // hooks.py:320 is a setdefault: the key is always there afterwards, and a value the
        // payload sent stays, a null included.
        for (cwd, data, expected) in [
            (Some("/synthetic/a"), json!({}), json!("/synthetic/a")),
            (Some(""), json!({}), json!("")),
            (None, json!({}), Value::Null),
            (
                Some("/synthetic/a"),
                json!({"cwd": "/synthetic/b"}),
                json!("/synthetic/b"),
            ),
            (Some("/synthetic/a"), json!({"cwd": null}), Value::Null),
        ] {
            let mut hook = tool(data.clone());
            hook.cwd = cwd.map(Into::into);
            let seen = observed(hook, Some(SESSION)).await;
            assert_eq!(seen.data.get("cwd"), Some(&expected), "{cwd:?} {data}");
        }

        // core.py:266-272: only a non-empty metadata string fills an absent key.
        for (path, data, expected) in [
            (
                json!("/synthetic/p"),
                json!({}),
                Some(json!("/synthetic/p")),
            ),
            (json!(""), json!({}), None),
            (json!(7), json!({}), None),
            (
                json!("/synthetic/p"),
                json!({"project_path": null}),
                Some(Value::Null),
            ),
        ] {
            let mut hook = tool(data.clone());
            hook.metadata.insert("project_path".into(), path.clone());
            let seen = observed(hook, Some(SESSION)).await;
            assert_eq!(
                seen.data.get("project_path"),
                expected.as_ref(),
                "{path} {data}"
            );
        }
    }

    #[tokio::test]
    async fn driver_writes_the_verified_session_id_into_metadata() {
        // Python reads its session id from this key (hooks.py:302), so the two never differ
        // there. The verified id replaces any value; with no verified id none is left.
        let verified = json!(SESSION.to_string());
        for (stored, session_id, expected) in [
            (None, Some(SESSION), Some(&verified)),
            (Some(json!("")), Some(SESSION), Some(&verified)),
            (Some(Value::Null), Some(SESSION), Some(&verified)),
            (Some(json!("fixture-other")), Some(SESSION), Some(&verified)),
            (Some(json!("fixture-other")), None, None),
        ] {
            let mut hook = tool(json!({}));
            hook.metadata
                .insert("_mcp_proxy_duplicate_before_tool".into(), json!(true));
            if let Some(stored) = &stored {
                hook.metadata.insert(SESSION_KEY.into(), stored.clone());
            }
            let seen = observed(hook, session_id).await;
            assert_eq!(seen.metadata.get(SESSION_KEY), expected, "{stored:?}");
            assert_eq!(
                seen.metadata.get("_mcp_proxy_duplicate_before_tool"),
                Some(&json!(true))
            );
        }
    }

    #[tokio::test]
    async fn rule_conditions_read_the_prepared_event() {
        let row = |id, variable: &str, when: String| StoredRule {
            id: Uuid::from_u128(id),
            name: variable.into(),
            definition: Some(json!({
                "event": "before_tool",
                "mandatory": true,
                "when": when,
                "effects": [{"type": "set_variable", "variable": variable, "value": true}],
            })),
            ..note_row()
        };
        let rows = vec![
            row(
                1,
                "fixture_session",
                format!("event.metadata.get('{SESSION_KEY}') == '{SESSION}'"),
            ),
            row(
                2,
                "fixture_cwd",
                "event.data.get('cwd') == '/synthetic/a'".into(),
            ),
        ];
        let mut hook = tool(json!({}));
        hook.cwd = Some("/synthetic/a".into());
        let outcome = drive(
            rows,
            Seams::default(),
            &mut hook,
            Some(SESSION),
            EpochScope::Local,
        )
        .await
        .expect("completed fixture pass");
        let seen = json!(true);
        assert_eq!(
            ["fixture_session", "fixture_cwd"].map(|name| outcome.eager_changes.get(name)),
            [Some(&seen), Some(&seen)]
        );
    }

    #[tokio::test]
    async fn enforcement_receives_the_prepared_data() {
        let enforcement = Arc::new(RecordingEnforcement::default());
        let seams = Seams {
            enforcement: enforcement.clone(),
            ..Seams::default()
        };
        let mut hook = tool(json!({"tool_name": "fixture_tool", "toolArgs": {"note": "sample"}}));
        drive(
            Vec::new(),
            seams,
            &mut hook,
            Some(SESSION),
            EpochScope::Local,
        )
        .await
        .expect("completed fixture event");
        let tool_input = json!({"note": "sample"});
        assert_eq!(
            enforcement.calls(),
            [
                EnforcementCall::Agent {
                    tool_input: tool_input.clone(),
                    base_merge_write: false,
                },
                EnforcementCall::Step { tool_input },
            ]
        );
    }

    #[tokio::test]
    async fn unprepared_event_reaches_no_reader() {
        let seen = Arc::new(SeenEvents::default());
        let enforcement = Arc::new(RecordingEnforcement::default());
        let seams = Seams {
            observers: seen.clone(),
            enforcement: enforcement.clone(),
            ..Seams::default()
        };
        let mut hook = tool(json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git -C /synthetic/node/checkout merge --ff-only fixture"},
        }));
        hook.cwd = Some("/synthetic/node/checkout".into());
        let result = drive(
            Vec::new(),
            seams,
            &mut hook,
            Some(SESSION),
            EpochScope::Remote(MACHINE),
        )
        .await;
        assert_eq!(result.err(), Some(DriverError::InputUnavailable));
        // Enforcement runs before the pass, so no call here means no pass either.
        assert_eq!((seen.events(), enforcement.calls()), (vec![], vec![]));
    }

    /// Records the `source` each pass reads. A Grok post-compact event has two triggers, which
    /// the driver's own pass does not take yet.
    #[derive(Default)]
    struct SourcePass {
        inner: ScriptedPass,
        sources: Vec<Option<Value>>,
    }

    impl PassRunner for SourcePass {
        fn evaluate<'a>(
            &'a mut self,
            triggers: &'a [RuleTriggerEvent],
            data: &'a Map<String, Value>,
            variables: &'a Map<String, Value>,
            facts: &'a Map<String, Value>,
            mode: PassMode,
        ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
            self.sources.push(data.get("source").cloned());
            self.inner.evaluate(triggers, data, variables, facts, mode)
        }
    }

    async fn source_read(hook: &HookEvent) -> Result<Vec<Option<Value>>, DriverError> {
        let variables = Map::new();
        let mut pass = SourcePass::default();
        driver_cases::DriverLifecycle::run(
            &lifecycle_rewrite::subject(Seams::default()),
            driver_cases::LifecycleContext {
                event: hook,
                session_id: Some(SESSION),
                project: gobby_workflows::engine::driver::PassProject::GlobalOnly,
                tool_classes: &ToolClassPolicy::default(),
                variables: &variables,
                can_rewrite_input: false,
                supports_model_context: false,
                is_spawned_agent: false,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                base_merge_write: false,
                base_merge_git_step: false,
                config: Default::default(),
            },
            &mut pass,
        )
        .await?;
        Ok(pass.sources)
    }

    // core.py:282-288.
    #[tokio::test]
    async fn grok_post_compact_source_reads_as_compact() {
        use HookEventType::{PostCompact, SessionStart};
        use SessionSource::{Claude, Grok};

        let compact = json!({"source": "compact"});
        for (kind, provider, data, expected) in [
            (PostCompact, Grok, json!({}), &compact),
            (PostCompact, Grok, json!({"source": "auto"}), &compact),
            (PostCompact, Grok, json!({"source": null}), &compact),
            (PostCompact, Grok, json!({"source": 7}), &compact),
            (
                PostCompact,
                Grok,
                json!({"source": "startup"}),
                &json!({"source": "startup"}),
            ),
            (
                PostCompact,
                Grok,
                json!({"source": "resume"}),
                &json!({"source": "resume"}),
            ),
            (
                PostCompact,
                Grok,
                json!({"source": "clear"}),
                &json!({"source": "clear"}),
            ),
            (PostCompact, Grok, compact.clone(), &compact),
            (
                PostCompact,
                Claude,
                json!({"source": "auto"}),
                &json!({"source": "auto"}),
            ),
            (
                SessionStart,
                Grok,
                json!({"source": "auto"}),
                &json!({"source": "auto"}),
            ),
        ] {
            let sources = source_read(&event(kind, provider, data.clone()))
                .await
                .expect("completed fixture event");
            assert_eq!(
                sources,
                [expected.get("source").cloned()],
                "{kind:?} {provider:?} {data}"
            );
        }

        // Python's set membership raises on an unhashable source, which fails the evaluation.
        for source in [json!([]), json!({})] {
            let hook = event(PostCompact, Grok, json!({"source": source}));
            assert_eq!(
                source_read(&hook).await,
                Err(DriverError::InputUnavailable),
                "{source}"
            );
        }
    }

    // event_utils.py:104-114 and core.py:302-303.
    #[tokio::test]
    async fn manual_compact_arms_the_turn_end_bypass() {
        use HookEventType::{PostCompact, PreCompact};

        for (kind, data, armed) in [
            (PreCompact, json!({"trigger": "manual"}), true),
            (PreCompact, json!({"trigger": "USER"}), true),
            (PreCompact, json!({"trigger": "clear"}), true),
            (PreCompact, json!({"trigger": "Compact"}), true),
            (PreCompact, json!({"trigger": "compress"}), true),
            (
                PreCompact,
                json!({"trigger": "auto", "custom_instructions": ""}),
                true,
            ),
            (PreCompact, json!({"custom_instructions": false}), true),
            (PreCompact, json!({"trigger": "auto"}), false),
            (PreCompact, json!({"trigger": " manual"}), false),
            (PreCompact, json!({"trigger": ["manual"]}), false),
            (PreCompact, json!({"custom_instructions": null}), false),
            (PreCompact, json!({}), false),
            (PostCompact, json!({"trigger": "manual"}), false),
        ] {
            let outcome = run_case(
                &lifecycle_rewrite::subject(Seams::default()),
                &event(kind, SessionSource::Claude, data.clone()),
                &Map::new(),
                &mut ScriptedPass::default(),
            )
            .await
            .expect("completed fixture compact");
            assert_eq!(
                outcome.eager_changes.get(BYPASS),
                armed.then_some(&json!(true)),
                "{kind:?} {data}"
            );
        }
    }
}

/// core.py:305-349: the project, the config switches, the survey flag and the facts of one pass.
mod eval_context {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use driver_cases::{Admission, ObserveNote, PassMode, PassRunner, Probe, input, note_row};
    use gobby_core::route_family::BoxFut;
    use gobby_workflows::definitions::StoredRule;
    use gobby_workflows::engine::driver::{DriverInput, DriverOutcome, PassProject, RuleDriver};
    use gobby_workflows::engine::eval_context::{
        ProjectRecord, ReleaseBounds, RuleConfig, SurveyScope,
    };
    use gobby_workflows::engine::pass::PassOutcome;
    use gobby_workflows::engine::tool_class::ToolClassPolicy;
    use gobby_workflows::event::{HookEvent, SessionSource};
    use lifecycle_rewrite::{
        ProxyResult, RecordingEnforcement, ScriptedPasses, ScriptedProxy, Seams, pass, proxy_hook,
        replay,
    };
    use observer_reads::event;
    use serde_json::Value;
    use uuid::Uuid;

    const SESSION: Uuid = Uuid::from_u128(530);
    const PROJECT: Uuid = Uuid::from_u128(531);
    const SURVEY: &str = "_gobby_feedback_survey_active";

    /// A fact's name and the value that would open a gate.
    type OwedFact = (&'static str, fn() -> Value);

    /// The facts Python computes before the pass and native does not produce yet.
    const OWED: [OwedFact; 8] = [
        ("foreign_dirty_edit_conflict", || json!("")),
        ("foreign_staged_commit_conflict", || json!("")),
        ("found_work_shirk", || json!(false)),
        ("found_work_shirk_confirmed", || json!(false)),
        ("terminal_validation_failure", || json!(false)),
        ("terminal_validation_failure_commands", || json!([])),
        ("unclaimed_found_work", || json!(false)),
        ("unclaimed_found_work_tasks", || json!([])),
    ];

    /// The names Python sets before every pass (hooks.py:739-745, core.py:396-399). The dirty
    /// and edit facts come from a read. The last four are the wait facts: Python starts them at
    /// False, False, None and False on every pass and reads them only on a turn end
    /// (core.py:351-354), so native binds those defaults off a turn end or without a session,
    /// and a bound turn end without its host leaves them unknown (#27173 F6).
    const OWED_ALWAYS: [OwedFact; 7] = [
        ("has_dirty_files", || json!(false)),
        ("has_target_task_dirty_files", || json!(false)),
        ("target_task_has_edits", || json!(false)),
        ("_has_active_agent_wait", || json!(false)),
        ("_has_active_coordination_wait", || json!(false)),
        ("_active_coordination_wait_count", || json!(0)),
        ("_has_durable_stop_wait", || json!(false)),
    ];

    fn rule(id: u128, name: &str, body: Value) -> StoredRule {
        StoredRule {
            id: Uuid::from_u128(id),
            name: name.into(),
            priority: i32::try_from(id).expect("small fixture priority"),
            definition: Some(body),
            ..note_row()
        }
    }

    fn block(id: u128, name: &str, when: &str, reason: &str) -> StoredRule {
        rule(
            id,
            name,
            json!({
                "event": "turn_end",
                "mandatory": true,
                "when": when,
                "effects": [{"type": "block", "reason": reason}],
            }),
        )
    }

    fn write(id: u128, variable: &str, value: Value) -> StoredRule {
        rule(
            id,
            "fixture-write",
            json!({
                "event": "turn_end",
                "mandatory": true,
                "effects": [{"type": "set_variable", "variable": variable, "value": value}],
            }),
        )
    }

    /// One turn-end pass of the driver's own runner over scripted facts and stored variables.
    async fn turn_end(
        rows: Vec<StoredRule>,
        stored: Value,
        facts: Value,
        mode: PassMode,
        config: RuleConfig,
    ) -> (DriverOutcome, Arc<Probe>) {
        let probe = Arc::new(Probe::default());
        *probe.persisted.lock().expect("fixture variables") = red9c_vars(stored);
        let lifecycle = ObserveNote {
            facts: red9c_vars(facts),
            mode,
            ..ObserveNote::standard(probe.clone())
        };
        let driver = driver_cases::subject(rows, probe.clone(), Arc::new(lifecycle))
            .with_rule_config(move || config);
        let classes = ToolClassPolicy::default();
        let mut admission = Admission(0);
        let mut hook = driver_cases::event(SessionSource::Claude);
        let outcome = driver
            .evaluate(input(&mut hook, Some(SESSION), &classes, &mut admission))
            .await
            .expect("completed fixture pass");
        (outcome, probe)
    }

    #[tokio::test]
    async fn stored_variable_never_answers_for_an_owed_fact() {
        let mut opened = Vec::new();
        for (name, falsy) in OWED.into_iter().chain(OWED_ALWAYS) {
            for mode in [PassMode::Full, PassMode::BlockEffectsOnly] {
                let stored = Value::Object(Map::from_iter([(name.to_owned(), falsy())]));
                let rows = vec![block(1, "fixture-gate", name, "Fixture gate")];
                let (outcome, probe) =
                    turn_end(rows, stored, json!({}), mode, RuleConfig::default()).await;
                if outcome.response.decision != HookDecision::Block {
                    opened.push(format!("{name} {mode:?}"));
                }
                // The stored variable itself is left alone.
                assert_eq!(probe.variables().get(name), Some(&falsy()), "{name}");
            }
        }
        assert!(opened.is_empty(), "{opened:#?}");
    }

    // evaluation.py:583 and :596-598: a fact name is protected for the whole pass.
    #[tokio::test]
    async fn earlier_write_never_answers_for_a_fact() {
        let mut opened = Vec::new();
        for (name, falsy) in OWED.into_iter().chain(OWED_ALWAYS) {
            for facts in [
                json!({}),
                Value::Object(Map::from_iter([(name.to_owned(), json!("fixture"))])),
            ] {
                let rows = vec![
                    write(1, name, falsy()),
                    block(2, "fixture-gate", name, "Fixture gate"),
                ];
                let (outcome, probe) = turn_end(
                    rows,
                    json!({}),
                    facts.clone(),
                    PassMode::Full,
                    RuleConfig::default(),
                )
                .await;
                if outcome.response.decision != HookDecision::Block {
                    opened.push(format!("{name} {facts}"));
                }
                assert_eq!(probe.variables().get(name), Some(&falsy()), "{name}");
            }
        }
        assert!(opened.is_empty(), "{opened:#?}");
    }

    // Python rewrites both variables before every pass (hooks.py:534-557 and :734).
    #[tokio::test]
    async fn stale_task_variable_never_opens_a_gate() {
        let mut opened = Vec::new();
        for (name, stale, not) in [
            ("target_task_has_edits", json!(false), ""),
            ("target_task_has_commits", json!(true), "not "),
        ] {
            for read in [format!("variables.get('{name}')"), name.to_owned()] {
                let gate = block(2, "fixture-gate", &format!("{not}{read}"), "Fixture gate");
                let stored = Value::Object(Map::from_iter([(name.to_owned(), stale.clone())]));
                for (label, rows, stored, kept) in [
                    ("absent", vec![gate.clone()], json!({}), None),
                    ("stored", vec![gate.clone()], stored, Some(&stale)),
                    (
                        "written",
                        vec![write(1, name, stale.clone()), gate.clone()],
                        json!({}),
                        Some(&stale),
                    ),
                ] {
                    let (outcome, probe) = turn_end(
                        rows,
                        stored,
                        json!({}),
                        PassMode::Full,
                        RuleConfig::default(),
                    )
                    .await;
                    if outcome.response.decision != HookDecision::Block {
                        opened.push(format!("{label}: {not}{read}"));
                    }
                    // The answer is for reading only: it is never stored.
                    assert_eq!(probe.variables().get(name), kept, "{label}: {read}");
                }
            }
        }
        assert!(opened.is_empty(), "{opened:#?}");
    }

    // Stricter than Python until both producers are ported. An unknown name would block here.
    #[tokio::test]
    async fn task_variables_answer_with_the_stricter_value() {
        let rows = vec![block(
            1,
            "fixture-gate",
            "not target_task_has_edits or target_task_has_commits \
             or not variables.get('target_task_has_edits') \
             or variables.get('target_task_has_commits')",
            "Fixture gate",
        )];
        let (outcome, _) = turn_end(
            rows,
            json!({"target_task_has_edits": false, "target_task_has_commits": true}),
            json!({}),
            PassMode::Full,
            RuleConfig::default(),
        )
        .await;
        assert_eq!(outcome.response.decision, HookDecision::Allow);
    }

    #[tokio::test]
    async fn variables_map_keeps_the_stored_value_under_a_fact_name() {
        let rows = vec![block(
            1,
            "fixture-gate",
            "variables.get('base_merge_write') == 'stored' and base_merge_write == 'fact'",
            "Fixture gate",
        )];
        let (outcome, _) = turn_end(
            rows,
            json!({"base_merge_write": "stored"}),
            json!({"base_merge_write": "fact"}),
            PassMode::Full,
            RuleConfig::default(),
        )
        .await;
        assert_eq!(outcome.response.decision, HookDecision::Block);
    }

    #[tokio::test]
    async fn block_reason_never_shows_a_stored_variable_as_a_fact() {
        let rows = || {
            vec![block(
                1,
                "fixture-gate",
                "True",
                "Fixture [{{ found_work_shirk }}]",
            )]
        };
        let mut shown = Vec::new();
        for facts in [json!({}), json!({"found_work_shirk": "fact-note"})] {
            let (outcome, _) = turn_end(
                rows(),
                json!({"found_work_shirk": "stored-note"}),
                facts,
                PassMode::Full,
                RuleConfig::default(),
            )
            .await;
            let reason = outcome.response.reason.expect("fixture denial");
            shown.push((
                reason.contains("stored-note"),
                reason.contains("[fact-note]"),
            ));
        }
        assert_eq!(shown, [(false, false), (false, true)]);
    }

    /// Records the facts each pass receives.
    struct FactsPass {
        inner: ScriptedPasses,
        facts: Vec<Value>,
    }

    impl FactsPass {
        fn new(results: impl IntoIterator<Item = PassOutcome>) -> Self {
            Self {
                inner: ScriptedPasses::new(results),
                facts: Vec::new(),
            }
        }
    }

    impl PassRunner for FactsPass {
        fn evaluate<'a>(
            &'a mut self,
            triggers: &'a [RuleTriggerEvent],
            data: &'a Map<String, Value>,
            variables: &'a Map<String, Value>,
            facts: &'a Map<String, Value>,
            mode: PassMode,
        ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
            self.facts.push(Value::Object(facts.clone()));
            self.inner.evaluate(triggers, data, variables, facts, mode)
        }
    }

    async fn run(
        seams: Seams,
        hook: &HookEvent,
        variables: Value,
        config: RuleConfig,
        base_merge_write: bool,
        pass: &mut dyn PassRunner,
    ) -> DriverOutcome {
        driver_cases::DriverLifecycle::run(
            &lifecycle_rewrite::subject(seams),
            driver_cases::LifecycleContext {
                event: hook,
                session_id: Some(SESSION),
                project: PassProject::GlobalOnly,
                tool_classes: &ToolClassPolicy::default(),
                variables: &red9c_vars(variables),
                can_rewrite_input: true,
                supports_model_context: false,
                is_spawned_agent: false,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                base_merge_write,
                base_merge_git_step: false,
                config,
            },
            pass,
        )
        .await
        .expect("completed fixture event")
    }

    /// Every supplied fact, less the names the event leaves owed.
    fn facts(base_merge_write: bool, owed: &[&str]) -> Value {
        let mut facts = red9c_vars(json!({
            "base_merge_git_step": false,
            "base_merge_write": base_merge_write,
            "commit_has_reviewable_paths": true,
            "commit_records_only_plan_paths": false,
            "foreign_dirty_edit_conflict": "",
            "foreign_landing_merge": false,
            "foreign_staged_commit_conflict": "",
            "found_work_shirk": false,
            "found_work_shirk_confirmed": false,
            "session_owned_reviewable_paths": null,
            "target_task_has_commits": false,
            "target_task_has_edits": false,
            "terminal_validation_failure": false,
            "terminal_validation_failure_commands": [],
            "unclaimed_found_work": false,
            "unclaimed_found_work_tasks": [],
            "_has_active_agent_wait": false,
            "_has_active_coordination_wait": false,
            "_active_coordination_wait_count": null,
            "_has_durable_stop_wait": false,
        }));
        for name in owed {
            assert!(facts.remove(*name).is_some(), "{name}");
        }
        Value::Object(facts)
    }

    /// Off a turn end the wait facts take Python's defaults (core.py:351-354, :396-399). A bound
    /// turn end without its host leaves them and the found-work facts unknown.
    #[tokio::test]
    async fn facts_default_only_where_python_computes_none() {
        use HookEventType::{AfterAgent, AfterTool, BeforeAgent, BeforeTool, Stop};

        let names = OWED.map(|(name, _)| name);
        let waits = OWED_ALWAYS.map(|(name, _)| name);
        let turn_end: Vec<&str> = names[2..].iter().chain(&waits[3..]).copied().collect();
        let turn_end = &turn_end[..];
        // A global-only event fails Python's project gate before any host read, so both
        // ownership facts are "" (hooks.py:582, :586-591, :619-620).
        for (kind, owed) in [
            (BeforeTool, &[][..]),
            (AfterTool, &[][..]),
            (BeforeAgent, &[][..]),
            (AfterAgent, &[][..]),
            (Stop, turn_end),
        ] {
            let mut seen = FactsPass::new([replay(Vec::new())]);
            run(
                Seams::default(),
                &event(kind, SessionSource::Claude, json!({})),
                json!({}),
                RuleConfig::default(),
                false,
                &mut seen,
            )
            .await;
            assert_eq!(seen.facts, [facts(false, owed)], "{kind:?}");
        }
    }

    /// The write admission belongs to the original input.
    #[tokio::test]
    async fn replay_reprojects_facts_without_the_write_admission() {
        let changed = red9c_vars(json!({"command": "fixture rewritten"}));
        let seams = Seams {
            proxies: Arc::new(ScriptedProxy::new(ProxyResult::Changed(changed))),
            ..Seams::default()
        };
        let mut seen = FactsPass::new([
            pass(None, vec![proxy_hook()], Vec::new()),
            replay(Vec::new()),
        ]);
        let hook = event(
            HookEventType::BeforeTool,
            SessionSource::Claude,
            json!({"tool_name": "Bash", "tool_input": {"command": "fixture original"}}),
        );
        run(
            seams,
            &hook,
            json!({}),
            RuleConfig::default(),
            true,
            &mut seen,
        )
        .await;
        // Global-only: both ownership facts are "" (hooks.py:582, :619-620).
        let expected = [true, false].map(|admitted| facts(admitted, &[]));
        assert_eq!(seen.facts, expected);
    }

    #[test]
    fn rule_config_reads_the_active_values() {
        let read = |values: Value| RuleConfig::from_values(&red9c_vars(values));
        let defaults = RuleConfig {
            enforcement_enabled: true,
            aggregate_blocks: true,
            survey: SurveyScope::Gobby,
            release_bounds: ReleaseBounds {
                lock_ms: 1000,
                statement_ms: 5000,
            },
            checkout_root_cache_max_entries: 1024,
            blocking_call_reserve: std::time::Duration::from_secs(2),
        };
        assert_eq!(read(json!({})), defaults);
        assert_eq!(RuleConfig::default(), defaults);

        // hooks.blocking_call_reserve is seconds, read as a Duration.
        let reserve = "hooks.blocking_call_reserve";
        assert_eq!(
            read(json!({reserve: 0.25})).blocking_call_reserve,
            std::time::Duration::from_millis(250)
        );
        assert_eq!(
            read(json!({reserve: 0})).blocking_call_reserve,
            std::time::Duration::ZERO
        );
        // A valid reserve too large for a Duration saturates and fails closed, never the default.
        assert_eq!(
            read(json!({reserve: 1e30})).blocking_call_reserve,
            std::time::Duration::MAX
        );
        // Config validation refuses these at write (ge=0; JSON carries no NaN, so NaN arrives
        // as null). One that reaches the read anyway keeps the default with one WARN naming
        // the key: never a negative Duration, never a panic.
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for value in [json!(-1), json!(-0.5), json!("2"), json!(null), json!([2])] {
            let log = Log::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            let config =
                tracing::subscriber::with_default(subscriber, || read(json!({reserve: value})));
            assert_eq!(config, defaults, "{value}");
            let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            let warnings = output
                .lines()
                .filter(|line| line.contains("WARN") && line.contains(reserve))
                .count();
            assert_eq!(warnings, 1, "{value}: {output}");
        }

        // Each release bound is a positive integer of milliseconds; anything else keeps its
        // default.
        let lock = "workflow.ownership_release_lock_timeout_ms";
        let statement = "workflow.ownership_release_statement_timeout_ms";
        assert_eq!(
            read(json!({lock: 250, statement: 750})).release_bounds,
            ReleaseBounds {
                lock_ms: 250,
                statement_ms: 750,
            }
        );
        // So is the root cache bound, a count of entries.
        let roots = "workflow.checkout_root_cache_max_entries";
        assert_eq!(read(json!({roots: 3})).checkout_root_cache_max_entries, 3);
        for value in [json!(0), json!(-5), json!(2.5), json!("250"), json!(null)] {
            assert_eq!(
                read(json!({lock: value, statement: value, roots: value})),
                defaults,
                "{value}"
            );
        }

        // `is False` and `is not False`: only the literal turns a switch off.
        for value in [
            json!(true),
            json!(null),
            json!(0),
            json!("false"),
            json!([]),
        ] {
            assert_eq!(
                read(json!({
                    "rules.enforcement_enabled": value,
                    "rules.aggregate_blocks": value,
                })),
                defaults,
                "{value}"
            );
        }
        assert_eq!(
            read(json!({"rules.enforcement_enabled": false, "rules.aggregate_blocks": false})),
            RuleConfig {
                enforcement_enabled: false,
                aggregate_blocks: false,
                ..defaults
            }
        );

        // session_feedback_survey.py:15-35.
        for (scope, expected) in [
            (json!("gobby"), SurveyScope::Gobby),
            (json!(" Gobby "), SurveyScope::Gobby),
            (json!(""), SurveyScope::Gobby),
            (json!("  "), SurveyScope::Gobby),
            (json!("all"), SurveyScope::All),
            (json!(" ALL\n"), SurveyScope::All),
            (json!("off"), SurveyScope::Off),
            (json!("fixture"), SurveyScope::Off),
            (json!(null), SurveyScope::Off),
            (json!(false), SurveyScope::Off),
            (json!(["all"]), SurveyScope::Off),
        ] {
            assert_eq!(
                read(json!({"session_feedback.survey": scope})).survey,
                expected,
                "{scope}"
            );
        }
    }

    #[tokio::test]
    async fn survey_flag_follows_the_scope_and_the_project_name() {
        let gobby = json!({"name": "gobby", "id": "fixture", "path": "/synthetic/a"});
        let other = json!({"name": "harbor", "id": "fixture", "path": "/synthetic/a"});
        for (survey, project, expected) in [
            (SurveyScope::All, &other, true),
            (SurveyScope::All, &Value::Null, true),
            (SurveyScope::Gobby, &gobby, true),
            (SurveyScope::Gobby, &other, false),
            (SurveyScope::Gobby, &json!({"name": "Gobby"}), false),
            (SurveyScope::Gobby, &json!({"name": null}), false),
            (SurveyScope::Gobby, &json!("gobby"), false),
            (SurveyScope::Gobby, &Value::Null, false),
            (SurveyScope::Off, &gobby, false),
        ] {
            let mut pass = ScriptedPasses::new([replay(Vec::new())]);
            let outcome = run(
                Seams::default(),
                &event(HookEventType::AfterTool, SessionSource::Claude, json!({})),
                json!({"project": project}),
                RuleConfig {
                    survey,
                    ..RuleConfig::default()
                },
                false,
                &mut pass,
            )
            .await;
            assert_eq!(
                (
                    outcome.eager_changes.get(SURVEY),
                    pass.variables[0].get(SURVEY)
                ),
                (Some(&json!(expected)), Some(&json!(expected))),
                "{survey:?} {project}"
            );
        }
    }

    // evaluation.py:831-835.
    #[tokio::test]
    async fn one_block_ends_the_pass_when_blocks_are_not_aggregated() {
        let rows = || {
            vec![
                block(1, "fixture-first", "True", "First"),
                block(2, "fixture-second", "True", "Second"),
            ]
        };
        for mode in [PassMode::Full, PassMode::BlockEffectsOnly] {
            for (aggregate_blocks, expected) in [
                (false, &["fixture-first"][..]),
                (true, &["fixture-first", "fixture-second"]),
            ] {
                let config = RuleConfig {
                    aggregate_blocks,
                    ..RuleConfig::default()
                };
                let (_, probe) = turn_end(rows(), json!({}), json!({}), mode, config).await;
                let audit = probe.block_audit.lock().expect("fixture block audit");
                let names: Vec<_> = audit.iter().map(|(name, _)| name.as_str()).collect();
                assert_eq!(names, expected, "{mode:?} {aggregate_blocks}");
            }
        }
    }

    /// One event through the real driver and lifecycle in the admitted project.
    struct Drive {
        rows: Vec<StoredRule>,
        seams: Seams,
        stored: Value,
        project: PassProject,
        answer: Result<Option<ProjectRecord>, DriverError>,
        config: RuleConfig,
    }

    impl Default for Drive {
        fn default() -> Self {
            Self {
                rows: Vec::new(),
                seams: Seams::default(),
                stored: json!({}),
                project: PassProject::Project(PROJECT),
                answer: Ok(None),
                config: RuleConfig::default(),
            }
        }
    }

    impl Drive {
        async fn run(
            self,
            hook: &mut HookEvent,
        ) -> (Result<DriverOutcome, DriverError>, Arc<Probe>, usize) {
            let probe = Arc::new(Probe::default());
            *probe.persisted.lock().expect("fixture variables") = red9c_vars(self.stored);
            *probe.project.lock().expect("fixture project") = Some(self.answer);
            let reads = Arc::new(AtomicUsize::new(0));
            let (count, config) = (reads.clone(), self.config);
            let driver = driver_cases::subject(
                self.rows,
                probe.clone(),
                Arc::new(lifecycle_rewrite::subject(self.seams)),
            )
            .with_rule_config(move || {
                count.fetch_add(1, Ordering::SeqCst);
                config
            });
            let classes = ToolClassPolicy::default();
            let mut admission = Admission(0);
            let result = driver
                .evaluate(DriverInput {
                    project: self.project,
                    ..input(hook, Some(SESSION), &classes, &mut admission)
                })
                .await;
            (result, probe, reads.load(Ordering::SeqCst))
        }
    }

    #[tokio::test]
    async fn enforcement_off_allows_before_any_gate() {
        let gate = rule(
            1,
            "fixture-gate",
            json!({
                "event": "before_tool",
                "mandatory": true,
                "effects": [{"type": "block", "reason": "Fixture gate"}],
            }),
        );
        let mut decisions = Vec::new();
        for enforcement_enabled in [false, true] {
            let enforcement = Arc::new(RecordingEnforcement::default());
            let observers = ScriptedObservers::new([(
                Kind::Interrupt,
                note("fixture_observed", json!("kept")),
            )]);
            let mut hook = event(
                HookEventType::BeforeTool,
                SessionSource::Claude,
                json!({"tool_name": "fixture_tool"}),
            );
            hook.cwd = Some("/synthetic/a".into());
            let (result, probe, config_reads) = Drive {
                rows: vec![gate.clone()],
                seams: Seams {
                    observers: Arc::new(observers),
                    enforcement: enforcement.clone(),
                    ..Seams::default()
                },
                stored: json!({"tool_block_pending": true, "_last_blocked_tool": "fixture_tool"}),
                config: RuleConfig {
                    enforcement_enabled,
                    ..RuleConfig::default()
                },
                ..Drive::default()
            }
            .run(&mut hook)
            .await;
            let outcome = result.expect("completed fixture event");
            assert_eq!(config_reads, 1, "one config read per event");
            decisions.push((
                outcome.response.decision,
                enforcement.calls().is_empty(),
                probe.loads.load(Ordering::SeqCst),
            ));
            if !enforcement_enabled {
                // The observer write and the project persist. No retry is charged and the survey
                // flag is not reached.
                assert_eq!(
                    probe.variables(),
                    red9c_vars(json!({
                        "tool_block_pending": true,
                        "_last_blocked_tool": "fixture_tool",
                        "fixture_observed": "kept",
                        "project": {"name": "Unknown", "id": "unknown", "path": "/synthetic/a"},
                    }))
                );
            }
        }
        assert_eq!(
            decisions,
            [
                (HookDecision::Allow, true, 0),
                (HookDecision::Block, false, 1),
            ]
        );
    }

    fn record(root: Option<&str>) -> Result<Option<ProjectRecord>, DriverError> {
        Ok(Some(ProjectRecord {
            name: "harbor".into(),
            root: root.map(Into::into),
        }))
    }

    // templating.py:105-113 and :157-213.
    #[tokio::test]
    async fn unresolved_project_is_read_once_and_persisted() {
        let id = PROJECT.to_string();
        let found = |path: &str| json!({"name": "harbor", "id": id, "path": path});
        let unknown = |path: &str| json!({"name": "Unknown", "id": "unknown", "path": path});
        let stored = json!({"name": "old", "id": "unknown", "path": "/synthetic/old", "extra": 1});
        for (label, variable, answer, cwd, data, expected) in [
            (
                "absent",
                None,
                record(Some("/synthetic/root")),
                None,
                json!({}),
                found("/synthetic/root"),
            ),
            (
                "unknown id keeps its other keys",
                Some(stored.clone()),
                record(Some("/synthetic/root")),
                None,
                json!({}),
                json!({"name": "harbor", "id": id, "path": "/synthetic/root", "extra": 1}),
            ),
            (
                "empty path",
                Some(found("")),
                record(Some("/synthetic/root")),
                None,
                json!({}),
                found("/synthetic/root"),
            ),
            (
                "text",
                Some(json!("harbor")),
                record(Some("/synthetic/root")),
                None,
                json!({}),
                found("/synthetic/root"),
            ),
            (
                "no checkout keeps the old path",
                Some(stored.clone()),
                record(None),
                Some("/synthetic/a"),
                json!({}),
                json!({"name": "harbor", "id": id, "path": "/synthetic/old", "extra": 1}),
            ),
            (
                "no checkout and no path takes the event cwd",
                None,
                record(None),
                Some("/synthetic/a"),
                json!({"cwd": "/synthetic/b"}),
                found("/synthetic/a"),
            ),
            (
                "then the payload cwd",
                None,
                record(None),
                Some(""),
                json!({"cwd": "/synthetic/b"}),
                found("/synthetic/b"),
            ),
            (
                "no cwd at all",
                None,
                record(None),
                None,
                json!({}),
                found(""),
            ),
            (
                "no project row",
                None,
                Ok(None),
                Some("/synthetic/a"),
                json!({}),
                unknown("/synthetic/a"),
            ),
            (
                "a failed read keeps the stored project",
                Some(stored.clone()),
                Err(DriverError::InputUnavailable),
                Some("/synthetic/a"),
                json!({}),
                stored.clone(),
            ),
            (
                "a failed read with nothing stored",
                None,
                Err(DriverError::InputUnavailable),
                Some("/synthetic/a"),
                json!({}),
                unknown("/synthetic/a"),
            ),
        ] {
            let mut hook = event(HookEventType::AfterTool, SessionSource::Claude, data);
            hook.cwd = cwd.map(Into::into);
            let (result, probe, _) = Drive {
                stored: variable.map_or(json!({}), |project| json!({"project": project})),
                answer,
                ..Drive::default()
            }
            .run(&mut hook)
            .await;
            result.expect("completed fixture event");
            assert_eq!(
                (
                    probe.variables().get("project"),
                    probe
                        .project_reads
                        .lock()
                        .expect("fixture reads")
                        .as_slice()
                ),
                (Some(&expected), &[PROJECT][..]),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn project_read_past_the_deadline_ends_the_event() {
        let mut hook = event(HookEventType::AfterTool, SessionSource::Claude, json!({}));
        let (result, probe, _) = Drive {
            answer: Err(DriverError::DeadlineExceeded),
            ..Drive::default()
        }
        .run(&mut hook)
        .await;
        assert_eq!(result.err(), Some(DriverError::DeadlineExceeded));
        assert_eq!(probe.variables(), Map::new());
    }

    // Born passing: today nothing reads or writes the project, and an unknown name blocks.
    #[tokio::test]
    async fn eval_context_born_passing_controls() {
        let resolved = json!({"name": "harbor", "id": "fixture", "path": "/synthetic/a"});
        let no_id = json!({"path": "/synthetic/a"});
        for (label, kind, stored, project, expected) in [
            (
                "resolved",
                HookEventType::AfterTool,
                json!({"project": resolved}),
                PassProject::Project(PROJECT),
                Some(&resolved),
            ),
            (
                "a path without an id",
                HookEventType::AfterTool,
                json!({"project": no_id}),
                PassProject::Project(PROJECT),
                Some(&no_id),
            ),
            (
                "global only",
                HookEventType::AfterTool,
                json!({}),
                PassProject::GlobalOnly,
                None,
            ),
            (
                "an event without a trigger",
                HookEventType::Interrupt,
                json!({}),
                PassProject::Project(PROJECT),
                None,
            ),
        ] {
            let mut hook = event(kind, SessionSource::Claude, json!({}));
            let (result, probe, _) = Drive {
                stored,
                project,
                answer: record(Some("/synthetic/root")),
                ..Drive::default()
            }
            .run(&mut hook)
            .await;
            result.expect("completed fixture event");
            assert_eq!(
                (
                    probe.variables().get("project"),
                    probe
                        .project_reads
                        .lock()
                        .expect("fixture reads")
                        .as_slice()
                ),
                (expected, &[][..]),
                "{label}"
            );
        }

        for (name, _) in OWED.into_iter().chain(OWED_ALWAYS) {
            let rows = vec![block(1, "fixture-gate", name, "Fixture gate")];
            let (outcome, _) = turn_end(
                rows,
                json!({}),
                json!({}),
                PassMode::Full,
                RuleConfig::default(),
            )
            .await;
            assert_eq!(outcome.response.decision, HookDecision::Block, "{name}");
        }
    }
}

/// hooks.py:581-620: the before-tool ownership facts, and the clean-ledger releases they find
/// applied once, after both facts are built and before the rules run (ruling 9568cc47).
mod ownership_facts {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::{Duration, Instant};

    use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
    use gobby_runtime::classifier::ValidationDetectionConfig;
    use gobby_workflows::engine::driver::PassProject;
    use gobby_workflows::engine::eval_context::RuleConfig;
    use gobby_workflows::engine::native_driver::{OwnershipHost, ReleaseError};
    use gobby_workflows::engine::observers::Read;
    use gobby_workflows::engine::tool_class::ToolClassPolicy;
    use gobby_workflows::engine::{
        CheckoutChanges, ClaimedTaskCarriers, CleanLedgerRelease, FactReads, ForeignPathOwner,
        FoundWorkAssistantRow, FoundWorkLinkedTask, OwnershipReadError, PathOwners, StopSessionRow,
        UnclaimedFoundWorkRow, git_changed_paths, git_conflicted_paths,
    };
    use gobby_workflows::event::{HookEvent, SessionSource};
    use gobby_workflows::evidence::{TranscriptEvidenceReads, TranscriptScope};
    use gobby_workflows::seams::PathKind;
    use lifecycle_rewrite::{RecordingEnforcement, ScriptedPasses, Seams, replay};
    use observer_reads::event;
    use serde_json::Value;
    use time::OffsetDateTime;
    use uuid::Uuid;

    const SESSION: Uuid = Uuid::from_u128(540);
    const PROJECT: Uuid = Uuid::from_u128(541);
    const ROOT: &str = "/main";
    const DIRTY: &str = "foreign_dirty_edit_conflict";
    const STAGED: &str = "foreign_staged_commit_conflict";
    const READ_DOWN: &str = "fixture ownership read down";
    /// foreign_dirty_edit.rs:45-47 with READ_DOWN as the cause.
    const EDIT_UNVERIFIED: &str = "Edit blocked: Gobby could not verify dirty-path ownership (fixture ownership read down). Fix that cause, or retry once the daemon and repository are available.";
    /// foreign_staged_commit.rs:75-77, reached with no read.
    const COMMIT_UNPROVABLE: &str = "Commit blocked: Gobby cannot prove this command's working directory or affected paths. Use valid shell syntax, a literal workdir and literal paths without patterns so checkout ownership can be verified.";

    /// One checkout at ROOT whose reads answer by meaning, so the producers keep their own order.
    #[derive(Default)]
    struct World {
        /// Live foreign owners by path; every path is git-backed and clean.
        owners: PathOwners,
        /// The cause every edit-target resolution fails with.
        resolve_error: Option<&'static str>,
    }

    fn git_reply(code: i32, stdout: &str) -> Result<GitOutput, GitChildError> {
        Ok(GitOutput {
            status: GitExit::Code(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        })
    }

    impl FactReads for World {
        fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
            Box::pin(async move { Read::Available(raw.to_owned()) })
        }

        fn worktree_branch_owner<'a>(
            &'a self,
            _project_id: &'a str,
            _branch: &'a str,
        ) -> BoxFut<'a, Read<Option<String>>> {
            Box::pin(async { Read::Missing })
        }

        fn clone_branch_owner<'a>(
            &'a self,
            _project_id: &'a str,
            _branch: &'a str,
        ) -> BoxFut<'a, Read<Option<String>>> {
            Box::pin(async { Read::Missing })
        }

        /// No operation in progress; a.rs is tracked and clean: ls-files lists it, and neither
        /// diff nor status reports it.
        fn git<'a>(
            &'a self,
            _cwd: &'a str,
            args: &'a [&'a str],
            _timeout: Duration,
        ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
            let has = |word: &str| args.contains(&word);
            let reply = if has("--verify") {
                git_reply(128, "")
            } else if has("--git-path") {
                git_reply(
                    0,
                    "/main/.git\n/main/.git\n/main/.git/rebase-merge\n/main/.git/rebase-apply\n",
                )
            } else if has("--show-toplevel") {
                git_reply(0, "/main\n")
            } else if has("ls-files") {
                git_reply(0, "a.rs\0")
            } else if has("diff") || has("status") {
                git_reply(0, "")
            } else {
                Err(GitChildError::SpawnFailed)
            };
            Box::pin(async move { reply })
        }

        fn changed_paths<'a>(
            &'a self,
            cwd: &'a str,
            changes: CheckoutChanges<'a>,
        ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
            Box::pin(git_changed_paths(self, cwd, changes))
        }

        fn conflicted_paths<'a>(
            &'a self,
            root: &'a str,
        ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
            Box::pin(git_conflicted_paths(self, root))
        }

        fn main_checkout_target<'a>(
            &'a self,
            _project_id: &'a str,
        ) -> BoxFut<'a, Read<(String, String)>> {
            Box::pin(async { Read::Missing })
        }

        fn session_has_capability<'a>(
            &'a self,
            _session_id: &'a str,
            _capability: &'a str,
        ) -> BoxFut<'a, Read<bool>> {
            Box::pin(async { Read::Missing })
        }

        fn active_coordination_wait_count<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> BoxFut<'a, Read<u64>> {
            Box::pin(async { Read::Available(0) })
        }

        fn has_active_agent_wait<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<bool>> {
            Box::pin(async { Read::Available(false) })
        }

        fn all_tasks_have_durable_stop_wait<'a>(
            &'a self,
            _task_ids: &'a [&'a str],
        ) -> BoxFut<'a, Read<bool>> {
            Box::pin(async { Read::Available(false) })
        }

        /// The tool cwd is a directory; every operation marker is missing.
        fn path_kinds<'a>(
            &'a self,
            cwd: Option<&'a str>,
            paths: &'a [&'a str],
        ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
            let kind = if cwd.is_none() {
                PathKind::Dir
            } else {
                PathKind::Missing
            };
            Box::pin(async move { Ok(vec![kind; paths.len()]) })
        }

        fn live_path_owners<'a>(
            &'a self,
            _root: &'a str,
            _exclude_session_id: &'a str,
            paths: Option<&'a BTreeSet<String>>,
        ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>> {
            let owners = self
                .owners
                .iter()
                .filter(|(path, _)| paths.is_none_or(|paths| paths.contains(*path)))
                .map(|(path, holders)| (path.clone(), holders.clone()))
                .collect();
            Box::pin(async move { Ok(owners) })
        }

        fn operation_identity<'a>(
            &'a self,
            _root: &'a str,
        ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
            Box::pin(async { Ok(None) })
        }

        fn file_fingerprints<'a>(
            &'a self,
            _root: &'a str,
            _paths: &'a BTreeSet<String>,
        ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
            Box::pin(async { BTreeMap::new() })
        }

        fn resolve_edit_target<'a>(
            &'a self,
            raw: &'a str,
            _cwd: Option<&'a str>,
            _project_id: &'a str,
        ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
            let reply = match self.resolve_error {
                Some(cause) => Err(OwnershipReadError::Unavailable(cause.into())),
                None => Ok(Some((ROOT.to_owned(), raw.to_owned()))),
            };
            Box::pin(async move { reply })
        }

        fn git_backed_targets<'a>(
            &'a self,
            _root: &'a str,
            paths: &'a BTreeSet<String>,
        ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
            Box::pin(async move { Ok(paths.clone()) })
        }

        fn claimed_task_carriers<'a>(
            &'a self,
            _session_id: &'a str,
            _root: &'a str,
            _paths: &'a BTreeSet<String>,
        ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>> {
            Box::pin(async { Ok(ClaimedTaskCarriers::default()) })
        }

        fn has_calls_in_flight<'a>(
            &'a self,
            _root: &'a str,
            _current_execution_id: Option<&'a str>,
        ) -> BoxFut<'a, Read<bool>> {
            Box::pin(async { Read::Available(false) })
        }

        fn unclaimed_found_work_candidates<'a>(
            &'a self,
            _session_id: &'a str,
            _armed_after: OffsetDateTime,
        ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
            Box::pin(async { Read::Available(Vec::new()) })
        }

        fn found_work_assistant_row<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
            Box::pin(async { Read::Missing })
        }

        fn found_work_linked_tasks<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
            Box::pin(async { Read::Available(Vec::new()) })
        }

        fn found_work_stop_session<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> BoxFut<'a, Read<StopSessionRow>> {
            Box::pin(async { Read::Missing })
        }

        fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>> {
            Box::pin(async { Read::Missing })
        }

        fn found_work_project_metadata<'a>(
            &'a self,
            _project_path: &'a str,
        ) -> BoxFut<'a, Read<Map<String, Value>>> {
            Box::pin(async { Read::Missing })
        }

        fn found_work_transcript<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>> {
            Box::pin(async { Read::Missing })
        }

        fn confirm_found_work_shirk<'a>(
            &'a self,
            _message: &'a str,
            _user_prompt: &'a str,
        ) -> BoxFut<'a, Read<bool>> {
            Box::pin(async { Read::Missing })
        }

        fn found_work_session_live<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<bool>> {
            Box::pin(async { Read::Missing })
        }

        fn found_work_scratchpad_scope<'a>(
            &'a self,
            _project_path: Option<&'a str>,
            _paths: &'a [&'a str],
        ) -> BoxFut<'a, Read<bool>> {
            Box::pin(async { Read::Missing })
        }
    }

    /// Lends the host half and records the facts, the release calls and their order.
    struct OwnershipPass {
        inner: ScriptedPasses,
        world: Option<World>,
        project_path: Option<String>,
        release_result: Result<(), ReleaseError>,
        facts: Vec<Value>,
        releases: Vec<Vec<CleanLedgerRelease>>,
        log: Vec<&'static str>,
    }

    impl OwnershipPass {
        fn new(world: Option<World>) -> Self {
            Self {
                inner: ScriptedPasses::new([replay(Vec::new())]),
                world,
                project_path: Some(ROOT.into()),
                release_result: Ok(()),
                facts: Vec::new(),
                releases: Vec::new(),
                log: Vec::new(),
            }
        }

        /// The two ownership facts each pass saw; None is an unknown name.
        fn conflicts(&self) -> Vec<(Option<Value>, Option<Value>)> {
            self.facts
                .iter()
                .map(|facts| (facts.get(DIRTY).cloned(), facts.get(STAGED).cloned()))
                .collect()
        }
    }

    impl PassRunner for OwnershipPass {
        fn ownership(&mut self) -> BoxFut<'_, Option<OwnershipHost<'_>>> {
            let host = self.world.as_ref().map(|world| OwnershipHost {
                reads: world,
                project_path: self.project_path.clone(),
                tool_cwd: Some(ROOT.into()),
            });
            Box::pin(async move { host })
        }

        fn release_clean_ledger<'a>(
            &'a mut self,
            releases: &'a [CleanLedgerRelease],
        ) -> BoxFut<'a, Result<(), ReleaseError>> {
            self.log.push("release");
            self.releases.push(releases.to_vec());
            let result = self.release_result;
            Box::pin(async move { result })
        }

        fn evaluate<'a>(
            &'a mut self,
            triggers: &'a [RuleTriggerEvent],
            data: &'a Map<String, Value>,
            variables: &'a Map<String, Value>,
            facts: &'a Map<String, Value>,
            mode: PassMode,
        ) -> BoxFut<'a, Result<PassOutcome, DriverError>> {
            self.log.push("evaluate");
            self.facts.push(Value::Object(facts.clone()));
            self.inner.evaluate(triggers, data, variables, facts, mode)
        }
    }

    async fn run(
        hook: &HookEvent,
        session_id: Option<Uuid>,
        project: PassProject,
        pass: &mut OwnershipPass,
    ) -> DriverOutcome {
        run_with(Seams::default(), hook, session_id, project, pass).await
    }

    async fn run_with(
        seams: Seams,
        hook: &HookEvent,
        session_id: Option<Uuid>,
        project: PassProject,
        pass: &mut OwnershipPass,
    ) -> DriverOutcome {
        DriverLifecycle::run(
            &lifecycle_rewrite::subject(seams),
            LifecycleContext {
                event: hook,
                session_id,
                project,
                tool_classes: &ToolClassPolicy::default(),
                variables: &Map::new(),
                can_rewrite_input: true,
                supports_model_context: false,
                is_spawned_agent: false,
                deadline: Instant::now() + Duration::from_secs(5),
                base_merge_write: false,
                base_merge_git_step: false,
                config: RuleConfig::default(),
            },
            pass,
        )
        .await
        .expect("completed fixture event")
    }

    fn before_tool(data: Value) -> HookEvent {
        event(HookEventType::BeforeTool, SessionSource::Claude, data)
    }

    /// A shell write of a.rs whose command is a git commit.
    fn shell_write(command: &str) -> HookEvent {
        before_tool(json!({
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "canonical_tool_kind": "write",
            "canonical_file_paths": ["a.rs"],
        }))
    }

    fn failing_reads() -> Option<World> {
        Some(World {
            resolve_error: Some(READ_DOWN),
            ..World::default()
        })
    }

    fn holder(session: &str) -> ForeignPathOwner {
        ForeignPathOwner {
            path: "a.rs".into(),
            session_ref: "gobby#11".into(),
            task_ref: "#11".into(),
            owner_session_id: session.into(),
            owner_task_id: Some("task-11".into()),
            ledger_task_id: Some("task-11".into()),
            edited_at: Some(10.0),
        }
    }

    /// a.rs is held by one live foreign session and git reports it clean.
    fn clean_foreign_ledger() -> Option<World> {
        Some(World {
            owners: PathOwners::from([("a.rs".to_owned(), vec![holder("foreign-11")])]),
            resolve_error: None,
        })
    }

    fn release() -> CleanLedgerRelease {
        CleanLedgerRelease {
            owner_session_id: "foreign-11".into(),
            checkout_root: ROOT.into(),
            paths: BTreeSet::from(["a.rs".to_owned()]),
        }
    }

    fn blank() -> (Option<Value>, Option<Value>) {
        (Some(json!("")), Some(json!("")))
    }

    /// Python's gates answer "" before any host read, and before a missing host could leave
    /// the facts unknown (hooks.py:582, :586-591, :619-620). The native session and project
    /// are typed (`Option<Uuid>`, `PassProject`), so None and GlobalOnly are the forms an empty
    /// Python session_id or project_id takes here.
    #[tokio::test]
    async fn python_gates_answer_before_the_host() {
        let project = PassProject::Project(PROJECT);
        for (label, world, session, project, project_path, expected) in [
            (
                "no session",
                failing_reads(),
                None,
                project,
                Some(ROOT),
                blank(),
            ),
            (
                "global only",
                failing_reads(),
                Some(SESSION),
                PassProject::GlobalOnly,
                Some(ROOT),
                blank(),
            ),
            (
                "no project path",
                failing_reads(),
                Some(SESSION),
                project,
                None,
                blank(),
            ),
            (
                "empty project path",
                failing_reads(),
                Some(SESSION),
                project,
                Some(""),
                blank(),
            ),
            (
                "no session, no host",
                None,
                None,
                project,
                Some(ROOT),
                blank(),
            ),
            (
                "global only, no host",
                None,
                Some(SESSION),
                PassProject::GlobalOnly,
                Some(ROOT),
                blank(),
            ),
            (
                "no host",
                None,
                Some(SESSION),
                project,
                Some(ROOT),
                (None, None),
            ),
        ] {
            let mut pass = OwnershipPass::new(world);
            pass.project_path = project_path.map(str::to_owned);
            run(
                &shell_write("git commit '*.rs'"),
                session,
                project,
                &mut pass,
            )
            .await;
            assert_eq!(pass.conflicts(), [expected], "{label}");
            assert_eq!(pass.log, ["evaluate"], "{label}");
        }
    }

    /// Staged-commit runs on every admitted before-tool event; dirty-edit only for a write
    /// with canonical paths (hooks.py:597-618).
    #[tokio::test]
    async fn both_producers_reach_the_pass() {
        let unprovable = || Some(json!(COMMIT_UNPROVABLE));
        for (label, data, expected) in [
            (
                "shell write",
                json!({
                    "tool_name": "Bash",
                    "tool_input": {"command": "git commit '*.rs'"},
                    "canonical_tool_kind": "write",
                    "canonical_file_paths": ["a.rs"],
                }),
                (Some(json!(EDIT_UNVERIFIED)), unprovable()),
            ),
            (
                "shell read",
                json!({
                    "tool_name": "Bash",
                    "tool_input": {"command": "git commit '*.rs'"},
                    "canonical_tool_kind": "read",
                    "canonical_file_paths": ["a.rs"],
                }),
                (Some(json!("")), unprovable()),
            ),
            (
                "shell write without paths",
                json!({
                    "tool_name": "Bash",
                    "tool_input": {"command": "git commit '*.rs'"},
                    "canonical_tool_kind": "write",
                    "canonical_file_paths": [],
                }),
                (Some(json!("")), unprovable()),
            ),
            (
                "native write",
                json!({
                    "tool_name": "Write",
                    "tool_input": {"file_path": "a.rs", "content": "fixture"},
                    "canonical_tool_kind": "write",
                    "canonical_file_path": "a.rs",
                }),
                (Some(json!(EDIT_UNVERIFIED)), Some(json!(""))),
            ),
        ] {
            let mut pass = OwnershipPass::new(failing_reads());
            run(
                &before_tool(data),
                Some(SESSION),
                PassProject::Project(PROJECT),
                &mut pass,
            )
            .await;
            assert_eq!(pass.conflicts(), [expected], "{label}");
        }
    }

    /// Both producers release the same clean path for the same owner. The lists pass through
    /// unmerged, staged first, in one call before the rules run; the release is idempotent (P4b).
    #[tokio::test]
    async fn clean_releases_apply_once_before_the_rules() {
        let mut pass = OwnershipPass::new(clean_foreign_ledger());
        run(
            &shell_write("git commit a.rs"),
            Some(SESSION),
            PassProject::Project(PROJECT),
            &mut pass,
        )
        .await;
        assert_eq!(pass.releases, [vec![release(), release()]]);
        assert_eq!(pass.log, ["release", "evaluate"]);
        assert_eq!(pass.conflicts(), [blank()]);

        let mut pass = OwnershipPass::new(Some(World::default()));
        run(
            &shell_write("git commit a.rs"),
            Some(SESSION),
            PassProject::Project(PROJECT),
            &mut pass,
        )
        .await;
        assert_eq!(pass.log, ["evaluate"], "no release found, no call");
    }

    /// Every ReleaseError kind is logged and passed over, as Python passes over OperationalError
    /// and PoolTimeout (commit_guard.py:749-754); the rules still run on the same facts.
    #[tokio::test]
    async fn release_errors_are_logged_and_passed_over() {
        for error in [ReleaseError::Database, ReleaseError::TimedOut] {
            let mut pass = OwnershipPass::new(clean_foreign_ledger());
            pass.release_result = Err(error);
            let outcome = run(
                &shell_write("git commit a.rs"),
                Some(SESSION),
                PassProject::Project(PROJECT),
                &mut pass,
            )
            .await;
            assert_eq!(pass.log, ["release", "evaluate"], "{error:?}");
            assert_eq!(pass.conflicts(), [blank()], "{error:?}");
            assert_eq!(outcome.response.decision, HookDecision::Allow, "{error:?}");
        }
    }

    /// hooks.py:581-620 builds the facts, and applies their releases, before the observers
    /// (:687) and before enforcement refuses the call (core.py:539-602). A refused native write
    /// still releases the clean path its dirty-edit check found.
    #[tokio::test]
    async fn refused_by_enforcement_the_release_is_still_applied() {
        let enforcement = Arc::new(RecordingEnforcement::default());
        let mut pass = OwnershipPass::new(clean_foreign_ledger());
        let outcome = run_with(
            Seams {
                enforcement: enforcement.clone(),
                ..Seams::default()
            },
            &before_tool(json!({
                "tool_name": "Write",
                "tool_input": {"file_path": "a.rs", "content": "fixture"},
                "canonical_tool_kind": "write",
                "canonical_file_path": "a.rs",
            })),
            Some(SESSION),
            PassProject::Project(PROJECT),
            &mut pass,
        )
        .await;
        assert_eq!(outcome.response.decision, HookDecision::Block);
        assert_eq!(enforcement.calls().len(), 1, "refused at agent enforcement");
        assert_eq!(pass.releases, [vec![release()]]);
        assert_eq!(pass.log, ["release"], "the rules never run");
    }
}

/// The git step of an admitted base merge (workflows/base_merge_commits.py:68-128).
mod base_merge_git_step {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use gobby_core::hook_ledger::EpochScope;
    use gobby_workflows::engine::driver::{DriverInput, DriverOutcome, PassProject, RuleDriver};
    use gobby_workflows::engine::tool_class::ToolClassPolicy;
    use gobby_workflows::event::SessionSource;
    use gobby_workflows::seams::{
        CheckoutFacts, NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
        PathFact, PathKind,
    };
    use serde_json::Value;
    use uuid::Uuid;

    use super::driver_cases::{Admission, Probe, input, note_row};
    use super::lifecycle_rewrite::{ProxyResult, ScriptedProxy, Seams, object};
    use super::observer_reads::event;
    use super::*;
    use gobby_workflows::definitions::StoredRule;

    const HOME: &str = "/synthetic/node";
    const ROOT: &str = "/synthetic/node/task-checkout";
    const OTHER: &str = "/synthetic/node/other-checkout";
    /// The task's main checkout, on `fixture-integration`.
    const MAIN: &str = "/synthetic/node/main-checkout";
    const INTEGRATION_TIP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const LANDING_TIP: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const UNRELATED_TIP: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const MERGE_BASE: &str = "dddddddddddddddddddddddddddddddddddddddd";
    /// The adapter's metadata mark for a shell call whose directory it cannot prove.
    const UNPROVEN: &str = "_native_shell_cwd_unproven";
    const MACHINE: Uuid = Uuid::from_u128(520);
    const SESSION: Uuid = Uuid::from_u128(521);
    const PROJECT: Uuid = Uuid::from_u128(522);

    /// The git state of ROOT. The merge brings in shared.txt and incoming.txt.
    #[derive(Clone)]
    struct Checkout {
        merge_head: Option<&'static str>,
        status: &'static str,
        staged: &'static str,
        conflicted: &'static str,
        /// The first argument of a git read that fails.
        failing: Option<&'static str>,
        reads: Arc<Mutex<Vec<String>>>,
    }

    impl Checkout {
        fn clean() -> Self {
            Self {
                merge_head: None,
                status: "",
                staged: "",
                conflicted: "",
                failing: None,
                reads: Arc::default(),
            }
        }

        /// The conflict is resolved and staged.
        fn merging() -> Self {
            Self {
                merge_head: Some(INTEGRATION_TIP),
                status: "M  shared.txt\n",
                staged: "shared.txt\0incoming.txt\0",
                ..Self::clean()
            }
        }

        fn conflicted() -> Self {
            Self {
                status: "UU shared.txt\n",
                staged: "shared.txt\0incoming.txt\0",
                conflicted: "shared.txt\0",
                ..Self::merging()
            }
        }
    }

    impl NodeCheckoutBackend for Checkout {
        fn read(
            &mut self,
            machine_id: Uuid,
            request: NodeRequest,
        ) -> Result<NodeReply, NodeReadError> {
            assert_eq!(machine_id, MACHINE);
            let (cwd, args) = match request {
                NodeRequest::Files { paths, .. } => {
                    let files = paths
                        .into_iter()
                        .map(|path| {
                            let resolved = match path.strip_prefix("~/") {
                                Some(rest) => Path::new(HOME).join(rest),
                                None => Path::new(ROOT).join(&path),
                            };
                            let resolved = resolved.to_string_lossy().into_owned();
                            let root = if resolved.starts_with(OTHER) {
                                OTHER
                            } else {
                                ROOT
                            };
                            PathFact {
                                kind: if resolved == root {
                                    PathKind::Dir
                                } else {
                                    PathKind::File
                                },
                                path,
                                resolved,
                                checkout_root: Some(root.into()),
                                git_common_dir: None,
                                project_root: Some(root.into()),
                                project_id: Some(PROJECT.to_string()),
                                data: None,
                                truncated: false,
                            }
                        })
                        .collect();
                    return Ok(NodeReply::Files(CheckoutFacts {
                        root: ROOT.into(),
                        project_id: PROJECT.to_string(),
                        home: HOME.into(),
                        temp_dir: "/synthetic/tmp".into(),
                        files,
                    }));
                }
                NodeRequest::Git { cwd, args, .. } => (cwd, args),
            };
            let args: Vec<_> = args
                .iter()
                .map(|arg| arg.to_str().expect("fixture argument"))
                .collect();
            self.reads
                .lock()
                .expect("fixture reads")
                .push(args.join(" "));
            let answer = match args.as_slice() {
                ["rev-parse", "--path-format=absolute", "--git-common-dir"] if cwd == MAIN => {
                    Some("/synthetic/node/main-checkout/.git\n")
                }
                ["symbolic-ref", "--quiet", "HEAD"] if cwd == MAIN => {
                    Some("refs/heads/fixture-integration\n")
                }
                _ if cwd != ROOT => panic!("unexpected Git request in {cwd}: {args:?}"),
                [verb, ..] if self.failing == Some(*verb) => None,
                ["rev-parse", "--verify", "-q", revision] => match *revision {
                    "MERGE_HEAD" => self.merge_head,
                    "refs/heads/fixture-integration^{commit}"
                    | "integration^{commit}"
                    | "FETCH_HEAD^{commit}" => Some(INTEGRATION_TIP),
                    "landing^{commit}" => Some(LANDING_TIP),
                    "feature^{commit}" => Some(UNRELATED_TIP),
                    _ => None,
                },
                ["merge-base", "HEAD", INTEGRATION_TIP] => Some(MERGE_BASE),
                ["status", "--porcelain", "--untracked-files=no"] => Some(self.status),
                ["diff", "-z", "--name-only", "--no-renames", "--cached"] => Some(self.staged),
                ["diff", "-z", "--name-only", "--diff-filter=U"] => Some(self.conflicted),
                [
                    "diff",
                    "-z",
                    "--name-only",
                    "--no-renames",
                    MERGE_BASE,
                    INTEGRATION_TIP,
                ] => Some("shared.txt\0incoming.txt\0"),
                _ => panic!("unexpected read-only Git request {args:?}"),
            };
            Ok(NodeReply::Git(NodeGitResult {
                exit_code: Some(i32::from(answer.is_none())),
                timed_out: false,
                stdout: answer.unwrap_or_default().as_bytes().to_vec(),
                stderr: String::new(),
                truncated: false,
            }))
        }
    }

    /// Whether a rule condition sees the git step admitted.
    async fn admitted(checkout: &Checkout, granted: bool, cwd: &str, data: Value) -> bool {
        let rule = rule(json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "base_merge_git_step",
            "effects": [{"type": "set_variable", "variable": "fixture_step", "value": true}],
        }));
        let lifecycle = Arc::new(lifecycle_rewrite::subject(Seams::default()));
        let outcome = drive(checkout, granted, cwd, data, vec![rule], lifecycle).await;
        outcome.eager_changes.get("fixture_step") == Some(&json!(true))
    }

    fn rule(body: Value) -> StoredRule {
        StoredRule {
            id: Uuid::from_u128(523),
            name: "fixture-git-step".into(),
            definition: Some(body),
            ..note_row()
        }
    }

    async fn drive(
        checkout: &Checkout,
        granted: bool,
        cwd: &str,
        data: Value,
        rules: Vec<StoredRule>,
        lifecycle: Arc<dyn DriverLifecycle>,
    ) -> DriverOutcome {
        let probe = Arc::new(Probe::default());
        if granted {
            probe
                .base_merge_checkouts
                .lock()
                .expect("fixture merge authority")
                .insert((SESSION, PROJECT, PathBuf::from(ROOT)), PathBuf::from(MAIN));
        }
        let backend = checkout.clone();
        let driver = driver_cases::subject(rules, probe, lifecycle).with_node_checkout(move || {
            crate::outside_worktree(backend.clone(), crate::DirTest::Operation)
        });
        let mut hook = event(HookEventType::BeforeTool, SessionSource::Claude, data);
        if let Some(mark) = hook.data.remove(UNPROVEN) {
            hook.metadata.insert(UNPROVEN.into(), mark);
        }
        hook.cwd = (!cwd.is_empty()).then(|| cwd.into());
        let classes = ToolClassPolicy::default();
        let mut admission = Admission(0);
        driver
            .evaluate(DriverInput {
                project: PassProject::Project(PROJECT),
                checkout_origin: EpochScope::Remote(MACHINE),
                ..input(&mut hook, Some(SESSION), &classes, &mut admission)
            })
            .await
            .expect("completed fixture pass")
    }

    fn shell(command: &str) -> Value {
        json!({"tool_name": "Bash", "tool_input": {"command": command}})
    }

    #[tokio::test]
    async fn admitted_merge_steps_reach_the_rules() {
        let (clean, merging, conflicted) = (
            Checkout::clean(),
            Checkout::merging(),
            Checkout::conflicted(),
        );
        let nothing_staged = Checkout {
            staged: "",
            ..Checkout::merging()
        };
        let targeted = format!("git -C {ROOT} merge --abort");
        let side = format!("{ROOT}/side");
        let mut answers = Vec::new();
        for (checkout, cwd, command) in [
            (&clean, ROOT, "git merge integration"),
            (&clean, ROOT, "git merge --no-ff --no-edit integration"),
            (&merging, ROOT, "git commit --no-edit"),
            (
                &merging,
                ROOT,
                "git commit -m 'Merge base: #1 (task/main), fixture.'",
            ),
            (&merging, ROOT, "git merge --continue"),
            (&merging, ROOT, "git merge --abort"),
            (&nothing_staged, ROOT, "git commit --no-edit"),
            (&conflicted, ROOT, "git add -- shared.txt"),
            (&conflicted, ROOT, "git add -- shared.txt ./shared.txt"),
            (&merging, OTHER, targeted.as_str()),
            (&merging, side.as_str(), "git merge --abort"),
        ] {
            answers.push((command, admitted(checkout, true, cwd, shell(command)).await));
        }
        // A call's own directory never selects the root: it equals the event's, or an absolute
        // `-C` names the root.
        for (name, command, workdir) in [
            ("same directory", "git merge --abort", ROOT),
            ("absolute target", targeted.as_str(), OTHER),
        ] {
            let data = json!({
                "tool_name": "Bash", "tool_input": {"command": command, "workdir": workdir},
            });
            answers.push((name, admitted(&merging, true, ROOT, data).await));
        }
        let refused: Vec<_> = answers.iter().filter(|(_, admitted)| !admitted).collect();
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[tokio::test]
    async fn other_git_steps_stay_gated() {
        let (clean, merging, conflicted) = (
            Checkout::clean(),
            Checkout::merging(),
            Checkout::conflicted(),
        );
        let foreign = Checkout {
            merge_head: Some(UNRELATED_TIP),
            ..Checkout::merging()
        };
        let foreign_conflict = Checkout {
            merge_head: Some(UNRELATED_TIP),
            ..Checkout::conflicted()
        };
        let unclean = Checkout {
            status: " M task.txt\n",
            ..Checkout::clean()
        };
        let extra_staged = Checkout {
            staged: "shared.txt\0task.txt\0",
            ..Checkout::merging()
        };
        let failing = |verb| Checkout {
            failing: Some(verb),
            ..Checkout::merging()
        };
        let (no_base, no_diff) = (failing("merge-base"), failing("diff"));
        let no_status = Checkout {
            failing: Some("status"),
            ..Checkout::clean()
        };
        let other = format!("git -C {OTHER} merge --abort");
        for (name, checkout, command) in [
            ("ref off the tips", &clean, "git merge feature"),
            // base_merge_commits.py:131-140: the main checkout's branch is the only tip.
            (
                "branch other than the main checkout's",
                &clean,
                "git merge landing",
            ),
            ("unknown ref", &clean, "git merge fixture-unknown"),
            ("fetched heads", &clean, "git merge FETCH_HEAD"),
            ("tracked changes", &unclean, "git merge integration"),
            ("status fails", &no_status, "git merge integration"),
            ("no merge to commit", &clean, "git commit --no-edit"),
            ("no merge to continue", &clean, "git merge --continue"),
            ("no merge to abort", &clean, "git merge --abort"),
            ("no merge to stage for", &clean, "git add -- shared.txt"),
            ("merge inside a merge", &merging, "git merge integration"),
            ("unadmitted merge, commit", &foreign, "git commit --no-edit"),
            ("unadmitted merge, abort", &foreign, "git merge --abort"),
            (
                "unadmitted merge, add",
                &foreign_conflict,
                "git add -- shared.txt",
            ),
            (
                "staged path of its own",
                &extra_staged,
                "git commit --no-edit",
            ),
            ("merge base fails", &no_base, "git commit --no-edit"),
            ("diff fails", &no_diff, "git commit --no-edit"),
            ("path not conflicted", &conflicted, "git add -- task.txt"),
            (
                "one path not conflicted",
                &conflicted,
                "git add -- shared.txt task.txt",
            ),
            ("resolved path", &merging, "git add -- shared.txt"),
            ("other checkout", &merging, other.as_str()),
        ] {
            assert!(
                !admitted(checkout, true, ROOT, shell(command)).await,
                "{name}"
            );
        }
        assert!(
            !admitted(&merging, false, ROOT, shell("git merge --abort")).await,
            "no grant"
        );
        let targeted = format!("git -C {ROOT} merge --abort");
        for (name, data) in [
            (
                "own directory elsewhere",
                json!({"tool_name": "Bash", "tool_input": {
                    "command": "git merge --abort", "workdir": OTHER,
                }}),
            ),
            (
                "unproven directory",
                json!({"tool_name": "Bash", "tool_input": {"command": "git merge --abort"},
                    UNPROVEN: true}),
            ),
            (
                "unproven directory, same path",
                json!({"tool_name": "Bash", UNPROVEN: true, "tool_input": {
                    "command": "git merge --abort", "workdir": ROOT,
                }}),
            ),
            (
                "unproven directory, absolute target",
                json!({"tool_name": "Bash", UNPROVEN: true, "tool_input": {"command": targeted}}),
            ),
            (
                "own directory below the root",
                json!({"tool_name": "Bash", "tool_input": {
                    "command": "git merge --abort", "workdir": format!("{ROOT}/side"),
                }}),
            ),
            (
                "own directory elsewhere, cwd key",
                json!({"tool_name": "Bash", "tool_input": {
                    "command": "git merge --abort", "cwd": OTHER,
                }}),
            ),
            (
                "own directory below the root, cwd key",
                json!({"tool_name": "Bash", "tool_input": {
                    "command": "git merge --abort", "cwd": format!("{ROOT}/side"),
                }}),
            ),
            (
                "own directory under a home mark",
                json!({"tool_name": "Bash", "tool_input": {
                    "command": "git merge --abort", "workdir": "~/task-checkout",
                }}),
            ),
            (
                "own directory elsewhere, relative target",
                json!({"tool_name": "Bash", "tool_input": {
                    "command": "git -C . merge --abort", "workdir": OTHER,
                }}),
            ),
            (
                "not a shell tool",
                json!({"tool_name": "Read", "tool_input": {
                    "file_path": "task.txt", "command": "git merge --abort",
                }}),
            ),
            (
                "two command texts",
                json!({"tool_name": "Bash", "command": "git status",
                    "tool_input": {"command": "git merge --abort"}}),
            ),
            (
                "two command texts in the input",
                json!({"tool_name": "Bash", "tool_input": {
                    "command": "git merge --abort", "cmd": "git status",
                }}),
            ),
        ] {
            assert!(!admitted(&merging, true, ROOT, data).await, "{name}");
        }
        let borrowed = json!({"tool_name": "Bash", "tool_input": {
            "command": "git merge --abort", "workdir": ROOT,
        }});
        assert!(
            !admitted(&merging, true, OTHER, borrowed).await,
            "own directory selects the root"
        );
        // An event without a directory, or with a relative one, proves no worktree.
        for cwd in ["", "task-checkout"] {
            for command in ["git merge --abort", targeted.as_str()] {
                assert!(
                    !admitted(&merging, true, cwd, shell(command)).await,
                    "directory {cwd:?}, {command}"
                );
            }
        }
        // Operands resolve against the directory the command runs in (:210-222).
        assert!(
            !admitted(
                &conflicted,
                true,
                &format!("{ROOT}/side"),
                shell("git add -- shared.txt")
            )
            .await,
            "same name in a subdirectory"
        );
    }

    // Text outside the closed grammar is refused before any read.
    #[tokio::test]
    async fn text_outside_the_grammar_reads_nothing() {
        for command in [
            "git merge --ff-only integration",
            "git merge --no-commit integration",
            "git merge --quit",
            "git add shared.txt",
            "git commit -m \"fixture message\"",
            "git commit -F message.txt",
            "git commit --no-edit ",
            "git commit --no-edit\n",
            "git commit --no-edit && git status",
            "git status",
        ] {
            let checkout = Checkout::merging();
            assert!(
                !admitted(&checkout, true, ROOT, shell(command)).await,
                "{command:?}"
            );
            assert!(
                checkout.reads.lock().expect("fixture reads").is_empty(),
                "{command:?}"
            );
        }
    }

    // The gate reads the final command, so it blocks in the replay alone, and only while the
    // replay still holds the step.
    #[tokio::test]
    async fn replay_keeps_the_step_only_behind_the_launcher() {
        const COMMIT: &str = "git commit --no-edit";
        let input = |command: &str| json!({"command": command});
        let mut answers = Vec::new();
        for (name, updates, proxied, last) in [
            (
                "launcher",
                None,
                Some(input("rtk git commit --no-edit")),
                "rtk git commit --no-edit",
            ),
            (
                "launcher, other text",
                None,
                Some(input("rtk git merge --abort")),
                "rtk git merge --abort",
            ),
            (
                "launcher, two spaces",
                None,
                Some(input("rtk  git commit --no-edit")),
                "rtk  git commit --no-edit",
            ),
            (
                "launcher, more text",
                None,
                Some(input("rtk git commit --no-edit && git status")),
                "rtk git commit --no-edit && git status",
            ),
            (
                "launcher, another field",
                None,
                Some(json!({"command": "rtk git commit --no-edit", "workdir": OTHER})),
                "rtk git commit --no-edit",
            ),
            (
                "another admitted form",
                Some(input("git merge --continue")),
                None,
                "git merge --continue",
            ),
        ] {
            let mut rules = vec![rule(json!({
                "event": "before_tool",
                "mandatory": true,
                "when": format!("base_merge_git_step and tool_input.get('command') == '{last}'"),
                "effects": [{"type": "block", "reason": "fixture"}],
            }))];
            if let Some(updates) = updates {
                rules.push(StoredRule {
                    id: Uuid::from_u128(524),
                    name: "fixture-rewrite".into(),
                    ..rule(json!({
                        "event": "before_tool",
                        "mandatory": true,
                        "effects": [{"type": "rewrite_input", "input_updates": updates}],
                    }))
                });
            }
            let proxy = Arc::new(ScriptedProxy::new(
                proxied.map_or(ProxyResult::Unchanged, |input| {
                    ProxyResult::Changed(object(input))
                }),
            ));
            let lifecycle = Arc::new(ProxyFixture(lifecycle_rewrite::subject(Seams {
                proxies: proxy.clone(),
                ..Seams::default()
            })));
            let merging = Checkout::merging();
            let outcome = drive(&merging, true, ROOT, shell(COMMIT), rules, lifecycle).await;
            assert_eq!(proxy.calls().len(), 1, "{name}");
            answers.push((name, outcome.response.decision == HookDecision::Block));
        }
        assert_eq!(
            answers,
            [
                ("launcher", true),
                ("launcher, other text", false),
                ("launcher, two spaces", false),
                ("launcher, more text", false),
                ("launcher, another field", false),
                ("another admitted form", false),
            ]
        );
    }
}

/// observer_commits.py:99-125: a credited commit keeps its credit and records no merge when its
/// HEAD has no second parent or its HEAD cannot be read. A remote delivery reads only its own
/// node: with that node absent or refusing, a hub checkout whose HEAD is a merge, at the very
/// cwd the event names, is never read in its place.
#[tokio::test]
async fn remote_merge_reads_keep_credit_without_second_parent_or_hub_fallback() {
    use driver_cases::{Admission, Probe, input};
    use gobby_core::hook_ledger::EpochScope;
    use gobby_workflows::engine::driver::{DriverInput, RuleDriver};
    use gobby_workflows::engine::tool_class::ToolClassPolicy;
    use gobby_workflows::event::SessionSource;
    use gobby_workflows::seams::{
        NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
    };
    use lifecycle_rewrite::Seams;
    use observer_reads::{ScriptedReads, event, observers};
    use std::process::Command;
    use std::sync::Mutex;
    use uuid::Uuid;

    const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const CWD: &str = "/synthetic/node/checkout";
    const HISTORY: &str = "_authored_merge_commits";
    const MACHINE: Uuid = Uuid::from_u128(508);

    #[derive(Clone, Copy)]
    enum Node {
        /// HEAD reads; `HEAD^2` exits 1, as git does for a commit with one parent.
        SingleParent,
        /// Every read fails.
        Refusing,
    }

    struct Checkout {
        node: Node,
        reads: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl NodeCheckoutBackend for Checkout {
        fn read(
            &mut self,
            machine_id: Uuid,
            request: NodeRequest,
        ) -> Result<NodeReply, NodeReadError> {
            assert_eq!(machine_id, MACHINE);
            let NodeRequest::Git {
                cwd,
                args,
                stdin,
                timeout_ms,
            } = request
            else {
                panic!("expected a bounded revision read, got {request:?}");
            };
            assert!(stdin.is_none());
            assert!((1..=5_000).contains(&timeout_ms));
            let args: Vec<_> = args
                .iter()
                .map(|arg| arg.to_str().expect("fixture argument").to_owned())
                .collect();
            self.reads
                .lock()
                .expect("revision reads")
                .push((cwd, args.join(" ")));
            let stdout = match (self.node, args.last().map(String::as_str)) {
                (Node::Refusing, _) => return Err(NodeReadError::TransportClosed),
                (Node::SingleParent, Some("HEAD^{commit}")) => format!("{HEAD}\n"),
                (Node::SingleParent, _) => String::new(),
            };
            Ok(NodeReply::Git(NodeGitResult {
                exit_code: Some(i32::from(stdout.is_empty())),
                timed_out: false,
                stdout: stdout.into_bytes(),
                stderr: String::new(),
                truncated: false,
            }))
        }
    }

    // A hub checkout whose HEAD is a merge: a hub read of it would record that HEAD.
    let hub = tempfile::tempdir().expect("hub checkout");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(hub.path())
            .output()
            .expect("run git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).expect("git output")
    };
    git(&["init", "-q", "-b", "fixture-main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    git(&["checkout", "-q", "-b", "fixture-side"]);
    git(&["commit", "-q", "--allow-empty", "-m", "side"]);
    git(&["checkout", "-q", "fixture-main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "main"]);
    git(&["merge", "-q", "--no-ff", "fixture-side", "-m", "merge"]);
    git(&["rev-parse", "--verify", "-q", "HEAD^2"]);
    let hub_cwd = hub.path().to_str().expect("hub checkout path").to_owned();

    let commit = ("git commit --no-edit", "[fixture-main abc1234] fixture\n");
    for (label, cwd, node, expected_reads) in [
        (
            "a commit with one parent",
            CWD,
            Some(Node::SingleParent),
            Some(vec![
                (
                    CWD.to_owned(),
                    "rev-parse --verify -q HEAD^{commit}".to_owned(),
                ),
                (CWD.to_owned(), format!("rev-parse --verify -q {HEAD}^2")),
            ]),
        ),
        (
            "an unreadable HEAD",
            CWD,
            Some(Node::Refusing),
            Some(vec![(
                CWD.to_owned(),
                "rev-parse --verify -q HEAD^{commit}".to_owned(),
            )]),
        ),
        // Whatever the refusing node is asked, it is asked at the event's cwd, and the hub
        // checkout there answers nothing.
        (
            "a refusing node over a hub merge checkout",
            hub_cwd.as_str(),
            Some(Node::Refusing),
            None,
        ),
        (
            "no node over a hub merge checkout",
            hub_cwd.as_str(),
            None,
            Some(Vec::new()),
        ),
    ] {
        let probe = Arc::new(Probe::default());
        let lifecycle = lifecycle_rewrite::subject(Seams {
            observers: observers(Arc::new(ScriptedReads::default())),
            ..Seams::default()
        });
        let reads = Arc::new(Mutex::new(Vec::new()));
        let mut driver = driver_cases::subject(Vec::new(), probe.clone(), Arc::new(lifecycle));
        if let Some(node) = node {
            let backend_reads = reads.clone();
            driver = driver.with_node_checkout(move || {
                crate::outside_worktree(
                    Checkout {
                        node,
                        reads: backend_reads.clone(),
                    },
                    crate::DirTest::Here,
                )
            });
        }
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let (command, output) = commit;
        let mut hook = event(
            HookEventType::AfterTool,
            SessionSource::Claude,
            json!({"tool_name": "Bash", "command": command, "tool_output": output}),
        );
        hook.cwd = Some(cwd.into());
        hook.machine_id = Some(MACHINE.to_string());
        let mut admission = Admission(0);
        let result = driver
            .evaluate(DriverInput {
                checkout_origin: EpochScope::Remote(MACHINE),
                ..input(
                    &mut hook,
                    Some(Uuid::from_u128(509)),
                    &classes,
                    &mut admission,
                )
            })
            .await
            .expect("passive observation completes");

        assert_eq!(result.response.decision, HookDecision::Allow, "{label}");
        let variables = probe.variables();
        assert_eq!(
            variables.get("task_has_commits"),
            Some(&json!(true)),
            "{label}"
        );
        assert_eq!(variables.get(HISTORY), None, "{label}");
        let reads = reads.lock().expect("revision reads").clone();
        match expected_reads {
            Some(expected) => assert_eq!(reads, expected, "{label}"),
            None => assert!(
                !reads.is_empty() && reads.iter().all(|(at, _)| at == cwd),
                "{label}: {reads:?}"
            ),
        }
    }
}

/// How a node delivery's worktree-root probe tests its cwd.
#[derive(Clone, Copy)]
pub(crate) enum DirTest {
    /// The operation under test never reads the cwd's facts, so the one node answers here that
    /// the cwd is a directory.
    Here,
    /// The operation reads the cwd's facts itself: its fixture answers the probe's identical
    /// read, and the node gives that same answer when the operation asks again.
    Operation,
}

/// A node delivery's worktree-root probe, kept apart from the operation under test. The probe
/// tests that the cwd is a directory, then asks `git rev-parse --show-toplevel` there; the one
/// node answers that the cwd is outside any git worktree, so no worktree root is found. No
/// operation under test reads `--show-toplevel`. Every other read goes to `operation`.
pub(crate) struct OutsideWorktree<B> {
    operation: B,
    dir_test: DirTest,
    /// The node's answer about the cwd, given again when it is asked again.
    cwd_facts: Option<gobby_workflows::seams::CheckoutFacts>,
}

pub(crate) fn outside_worktree<B>(operation: B, dir_test: DirTest) -> Box<OutsideWorktree<B>> {
    Box::new(OutsideWorktree {
        operation,
        dir_test,
        cwd_facts: None,
    })
}

impl<B: gobby_workflows::seams::NodeCheckoutBackend> gobby_workflows::seams::NodeCheckoutBackend
    for OutsideWorktree<B>
{
    fn read(
        &mut self,
        machine_id: uuid::Uuid,
        request: gobby_workflows::seams::NodeRequest,
    ) -> Result<gobby_workflows::seams::NodeReply, gobby_workflows::seams::NodeReadError> {
        use gobby_workflows::seams::{
            CheckoutFacts, NodeGitResult, NodeReply, NodeRequest, PathFact, PathKind,
        };
        match request {
            NodeRequest::Git { args, .. } if args.iter().any(|arg| arg == "--show-toplevel") => {
                Ok(NodeReply::Git(NodeGitResult {
                    exit_code: Some(128),
                    timed_out: false,
                    stdout: Vec::new(),
                    stderr: "fatal: not a git repository (or any of the parent directories)".into(),
                    truncated: false,
                }))
            }
            NodeRequest::Files {
                cwd,
                paths,
                read_limit: None,
            } if paths == [cwd.clone()] => {
                if let Some(facts) = &self.cwd_facts {
                    return Ok(NodeReply::Files(facts.clone()));
                }
                let facts = match self.dir_test {
                    DirTest::Here => CheckoutFacts {
                        root: cwd.clone(),
                        project_id: String::new(),
                        home: "/synthetic/node/home".into(),
                        temp_dir: "/synthetic/node/tmp".into(),
                        files: vec![PathFact {
                            path: cwd.clone(),
                            resolved: cwd,
                            kind: PathKind::Dir,
                            checkout_root: None,
                            git_common_dir: None,
                            project_root: None,
                            project_id: None,
                            data: None,
                            truncated: false,
                        }],
                    },
                    DirTest::Operation => {
                        let request = NodeRequest::Files {
                            cwd,
                            paths,
                            read_limit: None,
                        };
                        match self.operation.read(machine_id, request)? {
                            NodeReply::Files(facts) => facts,
                            reply => return Ok(reply),
                        }
                    }
                };
                self.cwd_facts = Some(facts.clone());
                Ok(NodeReply::Files(facts))
            }
            request => self.operation.read(machine_id, request),
        }
    }
}
