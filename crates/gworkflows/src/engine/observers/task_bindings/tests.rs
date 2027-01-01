use serde_json::json;
use time::OffsetDateTime;

use super::lifecycle::{CheckoutFacts, begin_turn_in, complete_in, start_in};
use super::*;

fn hook(kind: HookEventType, data: Value) -> HookEvent {
    HookEvent {
        event_type: kind,
        source: SessionSource::Codex,
        session_id: "provider-session".into(),
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: data.as_object().expect("tool data object").clone(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

fn state(value: Value) -> Map<String, Value> {
    value.as_object().expect("session variable object").clone()
}

/// The map that a binding or turn refers to.
fn shared_map<'a>(variables: &'a Map<String, Value>, holder: &Value) -> &'a Value {
    let key = holder["checkout_tasks"].as_str().expect("a reference");
    &variables["task_tool_checkout_maps"][key]
}

/// A turn's calls repeat the same registered checkouts, so equal maps are stored once (#27758).
#[test]
fn equal_checkout_maps_are_stored_once_and_leave_with_their_last_binding() {
    let call = |id: &str| {
        hook(
            HookEventType::BeforeTool,
            json!({"tool_name": "Bash", "verification_execution_id": id}),
        )
    };
    let facts = |roots: Value| CheckoutFacts {
        roots: state(roots),
        selected_lineage: BTreeSet::new(),
    };
    let first = facts(json!({"/owned": "owned", "/outside": null}));
    let reordered = facts(json!({"/outside": null, "/owned": "owned"}));
    let grown = facts(json!({"/owned": "owned", "/outside": null, "/new": null}));
    let mut variables = state(json!({"claimed_tasks": {"owned": {}}}));
    for (id, facts) in [
        ("one", &first),
        ("two", &reordered),
        ("background", &grown),
        ("bare", &CheckoutFacts::default()),
    ] {
        start_in(&mut variables, &call(id), facts);
    }
    let turn = hook(HookEventType::BeforeAgent, json!({"turn_id": "turn-1"}));
    assert!(begin_turn_in(&mut variables, &turn, &first));

    let maps = |variables: &Map<String, Value>| {
        variables["task_tool_checkout_maps"]
            .as_object()
            .expect("shared maps")
            .len()
    };
    let bindings = &variables[BINDINGS];
    assert_eq!(maps(&variables), 2);
    for holder in [
        &bindings["codex:one"],
        &bindings["codex:two"],
        &variables[TURN],
    ] {
        assert_eq!(
            shared_map(&variables, holder),
            &json!({"/owned": "owned", "/outside": null})
        );
    }
    assert_eq!(
        shared_map(&variables, &bindings["codex:background"]),
        &json!({"/owned": "owned", "/outside": null, "/new": null})
    );
    assert_eq!(bindings["codex:bare"]["checkout_tasks"], json!({}));

    // A prompt keeps the turn marker, a turn's end drops it, and a session's end drops all.
    variables[BINDINGS]["codex:background"]["background"] = json!(true);
    for (boundary, kept) in [
        (Boundary::Prompt, 2),
        (Boundary::TurnEnd, 1),
        (Boundary::SessionEnd, 0),
    ] {
        assert!(matches!(
            clear_pending(&mut variables, Uuid::nil(), boundary),
            Ok(true)
        ));
        assert_eq!(maps(&variables), kept, "{boundary:?}");
        if kept > 0 {
            shared_map(&variables, &variables[BINDINGS]["codex:background"])
                .as_object()
                .expect("the background call keeps its map");
        }
    }
}

/// A running background call keeps the map that it shares with the ended turn (#27758).
#[test]
fn a_map_shared_with_the_turn_stays_while_a_background_call_refers_to_it() {
    let facts = CheckoutFacts {
        roots: state(json!({"/owned": "owned"})),
        selected_lineage: BTreeSet::new(),
    };
    let mut variables = state(json!({"claimed_tasks": {"owned": {}}}));
    let turn = hook(HookEventType::BeforeAgent, json!({"turn_id": "turn-1"}));
    assert!(begin_turn_in(&mut variables, &turn, &facts));
    let call = hook(
        HookEventType::BeforeTool,
        json!({"tool_name": "Bash", "verification_execution_id": "background"}),
    );
    start_in(&mut variables, &call, &facts);
    variables[BINDINGS]["codex:background"]["background"] = json!(true);
    assert_eq!(
        variables[BINDINGS]["codex:background"]["checkout_tasks"],
        variables[TURN]["checkout_tasks"]
    );

    assert!(matches!(
        clear_pending(&mut variables, Uuid::nil(), Boundary::TurnEnd),
        Ok(true)
    ));
    assert!(!variables.contains_key(TURN));
    assert_eq!(
        shared_map(&variables, &variables[BINDINGS]["codex:background"]),
        &json!({"/owned": "owned"})
    );
    assert!(matches!(
        clear_pending(&mut variables, Uuid::nil(), Boundary::SessionEnd),
        Ok(true)
    ));
    assert_eq!(variables["task_tool_checkout_maps"], json!({}));
}

/// Python reads the same fixture in test_checkout_edit_attribution.py (#27758).
#[test]
fn a_started_call_stores_the_shared_map_that_python_reads() {
    let stored: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/shared_checkout_maps.json"
    ))
    .expect("the stored state");
    let mut variables = state(json!({
        "claimed_tasks": stored["claimed_tasks"],
        "task_selection_history": stored["task_selection_history"]
    }));
    let call = hook(
        HookEventType::BeforeTool,
        json!({"tool_name": "Bash", "verification_execution_id": "call"}),
    );
    let facts = CheckoutFacts {
        roots: state(json!({"/unowned": null, "/owned": "owned"})),
        selected_lineage: BTreeSet::new(),
    };
    start_in(&mut variables, &call, &facts);
    assert_eq!(Value::Object(variables), stored);
}

/// The queued hook of a completed call still has to credit its files or say that it cannot (#27453).
/// Without a hook the entry ends at the first boundary after its time, and always with its session.
/// A call that ends in both maps is one line.
#[test]
fn a_turn_boundary_keeps_only_the_shell_entries_that_wait_for_their_credit() {
    let now = OffsetDateTime::now_utc().unix_timestamp() as f64;
    let entries = |root: &str| {
        json!({
            "exec-1": {root: "/fixture", "completed_at": now},
            "exec-2": {root: "/fixture"},
            "exec-3": {root: "/fixture", "completed_at": now - 601.0},
        })
    };
    for (boundary, expected, warned) in [
        (Boundary::Prompt, vec!["exec-1"], vec!["exec-3"]),
        (Boundary::Interrupt, vec!["exec-1"], vec!["exec-3"]),
        (Boundary::TurnEnd, vec!["exec-1"], vec!["exec-3"]),
        (Boundary::SessionEnd, vec![], vec!["exec-1", "exec-3"]),
    ] {
        let logs = tempfile::NamedTempFile::new().expect("log file");
        let writer = std::sync::Mutex::new(logs.reopen().expect("log writer"));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(writer)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let mut variables = state(json!({
            "task_tool_bindings": {"codex:exec-1": {"pending": false}},
            "worktree_shell_calls": entries("root"),
            "claimed_shell_snapshots": entries("checkout_root"),
        }));
        assert!(matches!(
            clear_pending(&mut variables, Uuid::nil(), boundary),
            Ok(true)
        ));
        for name in SNAPSHOTS {
            let kept: Vec<_> = variables[name]
                .as_object()
                .expect("entries")
                .keys()
                .collect();
            assert_eq!(kept, expected, "{boundary:?} {name}");
        }
        let logged = std::fs::read_to_string(logs.path()).expect("log text");
        let lines: Vec<_> = logged.lines().collect();
        assert_eq!(lines.len(), warned.len(), "{boundary:?}: {lines:?}");
        for (line, call) in lines.iter().zip(warned) {
            assert!(line.contains(UNCREDITED) && line.contains(call), "{line}");
        }
    }
}

#[test]
fn task_binding_start_freezes_selection_checkouts_and_outer_call_id() {
    let before = hook(
        HookEventType::BeforeTool,
        json!({
            "tool_name": "Bash", "verification_execution_id": "call"
        }),
    );
    let mut before = before;
    before
        .metadata
        .insert("_native_shell_outer_call_id".into(), json!("outer"));
    let mut variables = state(json!({
        "claimed_tasks": {"leaf": {}, "owned": {}},
        "task_selection_history": [
            {"epoch": "1969-12-31T23:59:59+00:00", "task_id": "leaf"},
            {"epoch": "1970-01-01T00:00:01+00:00", "task_id": "future"}
        ],
        "unrelated": true
    }));
    let checkouts = CheckoutFacts {
        roots: state(
            json!({"/parent": "parent", "/owned": "owned", "/outside": "other", "/unowned": null}),
        ),
        selected_lineage: BTreeSet::from(["leaf".into(), "parent".into()]),
    };

    assert_eq!(
        start_in(&mut variables, &before, &checkouts),
        (BindingStart::Accepted, true)
    );
    let call = &variables[BINDINGS]["codex:call"];
    assert_eq!(
        call,
        &json!({
            "started_at": 0.0, "task_id": "leaf", "tool_name": "Bash", "pending": true,
            "fences_switch": true,
            "checkout_tasks": call["checkout_tasks"],
            "native_outer_call_id": "outer"
        })
    );
    assert_eq!(
        shared_map(&variables, call),
        &json!({"/parent": "leaf", "/owned": "owned", "/outside": null, "/unowned": null})
    );
    assert_eq!(
        start_in(&mut variables, &before, &checkouts),
        (BindingStart::Accepted, false)
    );
    assert_eq!(variables["unrelated"], true);

    let mut legacy = variables.clone();
    let legacy_call = &mut legacy.get_mut(BINDINGS).unwrap()["codex:call"];
    legacy_call["background"] = json!(false);
    legacy_call["anonymous"] = json!(false);
    legacy_call["source"] = json!("codex");
    let legacy_bytes = serde_json::to_vec(legacy_call).unwrap().len();
    let current_bytes = serde_json::to_vec(&variables[BINDINGS]["codex:call"])
        .unwrap()
        .len();
    assert_eq!(legacy_bytes, current_bytes + 54);
    let mut after = before;
    after.event_type = HookEventType::AfterTool;
    for bindings in [&mut variables, &mut legacy] {
        assert!(complete_in(bindings, &after));
        let settled = bindings[BINDINGS]["codex:call"].clone();
        assert_eq!(settled["pending"], false);
        assert_eq!(settled["background"], false);
        assert_eq!(settled["aliases"], json!([]));
        assert!(complete_in(bindings, &after));
        assert_eq!(bindings[BINDINGS]["codex:call"], settled);
    }
}

#[test]
fn task_binding_start_refuses_pending_native_agents_that_lost_their_claim() {
    let mut before = hook(
        HookEventType::BeforeTool,
        json!({
            "tool_name": "Edit", "verification_execution_id": "new"
        }),
    );
    before
        .metadata
        .insert("_native_subagent_binding".into(), json!(true));
    let mut variables = state(json!({
        "claimed_tasks": {"kept": {}},
        "task_tool_bindings": {
            "codex:stale": {"pending": true, "tool_name": "Agent", "task_id": "lost"},
            "codex:kept": {"pending": true, "tool_name": "Task", "task_id": "kept"},
            "codex:finished": {"pending": false, "tool_name": "Agent", "task_id": "old"}
        }
    }));
    let original = variables.clone();

    assert_eq!(
        start_in(&mut variables, &before, &CheckoutFacts::default()),
        (
            BindingStart::StaleNativeAgents(vec!["codex:stale".into()]),
            false
        )
    );
    assert_eq!(variables, original);
}

#[test]
fn task_binding_continuation_retains_a_running_shell_until_terminal_receipt() {
    let before = hook(
        HookEventType::BeforeTool,
        json!({
            "tool_name": "functions.write_stdin", "tool_input": {"session_id": 123},
            "verification_execution_id": "poll"
        }),
    );
    let mut variables = state(json!({"task_tool_bindings": {
        "codex:exec": {"aliases": ["codex:session:123"], "pending": true,
            "background": true, "fences_switch": true}
    }}));

    assert_eq!(
        start_in(&mut variables, &before, &CheckoutFacts::default()),
        (BindingStart::Accepted, true)
    );
    assert_eq!(
        variables[BINDINGS]["codex:exec"]["aliases"],
        json!(["codex:session:123", "codex:poll"])
    );
    assert_eq!(
        start_in(&mut variables, &before, &CheckoutFacts::default()),
        (BindingStart::Accepted, false)
    );

    let mut after = before;
    after.event_type = HookEventType::AfterTool;
    after.metadata.insert("is_failure".into(), json!(true));
    assert!(complete_in(&mut variables, &after));
    assert_eq!(variables[BINDINGS]["codex:exec"]["background"], true);

    after
        .data
        .insert("tool_result".into(), json!({"exit_code": 0}));
    assert!(complete_in(&mut variables, &after));
    assert_eq!(variables[BINDINGS]["codex:exec"]["pending"], false);
    assert_eq!(variables[BINDINGS]["codex:exec"]["background"], false);
}

#[test]
fn task_binding_anonymous_completion_respects_selection_epoch_and_abandonment() {
    let before = hook(HookEventType::BeforeTool, json!({"tool_name": "Read"}));
    let mut after = hook(HookEventType::AfterTool, json!({"tool_name": "Read"}));
    let mut variables = Map::new();
    assert_eq!(
        start_in(&mut variables, &before, &CheckoutFacts::default()),
        (BindingStart::Accepted, true)
    );
    let key = "codex:anonymous:1970-01-01T00:00:00+00:00";
    assert_eq!(variables[BINDINGS][key]["anonymous"], true);
    assert_eq!(variables[BINDINGS][key]["source"], "codex");
    assert_eq!(variables[BINDINGS][key]["selection_count"], 0);
    variables.insert(
        SELECTIONS.into(),
        json!([{"epoch": "1970-01-01T00:00:01+00:00", "task_id": null}]),
    );
    assert!(!complete_in(&mut variables, &after));
    variables.remove(SELECTIONS);
    variables.get_mut(BINDINGS).unwrap()[key]["abandoned"] = json!(true);
    assert!(!complete_in(&mut variables, &after));
    variables.get_mut(BINDINGS).unwrap()[key]["abandoned"] = json!(false);
    after
        .data
        .insert("_verification_pending".into(), json!(true));
    after.metadata.insert("is_failure".into(), json!(true));
    assert!(complete_in(&mut variables, &after));
    assert_eq!(variables[BINDINGS][key]["pending"], false);
}

#[test]
fn task_binding_completion_captures_shell_sessions_and_code_mode_cells() {
    let mut variables = state(json!({"task_tool_bindings": {
        "codex:shell": {"pending": true, "fences_switch": true},
        "codex:cell": {"pending": true, "fences_switch": false},
        "codex:read": {"pending": true, "fences_switch": false}
    }}));
    let running = "Chunk ID: fixture\nWall time: 1.0 seconds\nProcess running with session ID 42\n";
    let shell = hook(
        HookEventType::AfterTool,
        json!({
            "tool_name": "Bash", "verification_execution_id": "shell", "tool_response": running
        }),
    );
    let cell = hook(
        HookEventType::AfterTool,
        json!({
            "tool_name": "functions.exec", "verification_execution_id": "cell",
            "tool_output": "Script running with cell ID fixture-1"
        }),
    );
    let ordinary = hook(
        HookEventType::AfterTool,
        json!({
            "tool_name": "Read", "verification_execution_id": "read", "tool_response": running
        }),
    );

    assert!(complete_in(&mut variables, &shell));
    assert!(complete_in(&mut variables, &cell));
    assert!(complete_in(&mut variables, &ordinary));
    assert_eq!(
        variables[BINDINGS]["codex:shell"]["aliases"],
        json!(["codex:session:42"])
    );
    assert_eq!(
        variables[BINDINGS]["codex:cell"]["aliases"],
        json!(["codex:cell:fixture-1"])
    );
    assert_eq!(variables[BINDINGS]["codex:read"]["aliases"], json!([]));
    assert_eq!(variables[BINDINGS]["codex:read"]["pending"], false);
}

#[test]
fn task_binding_continuation_requires_a_unique_match_and_stops_a_claude_job() {
    let mut stop = hook(
        HookEventType::BeforeTool,
        json!({
            "tool_name": "TaskStop", "verification_execution_id": "stop",
            "tool_input": {"task_id": "fixture"}
        }),
    );
    stop.source = SessionSource::Claude;
    let mut variables = state(json!({"task_tool_bindings": {
        "claude:one": {"aliases": ["claude:job:fixture"], "pending": true, "background": true},
        "claude:two": {"aliases": ["claude:job:fixture"], "pending": true, "background": true}
    }}));
    let original = variables.clone();
    assert_eq!(
        start_in(&mut variables, &stop, &CheckoutFacts::default()),
        (BindingStart::Accepted, false)
    );
    assert_eq!(variables, original);
    variables
        .get_mut(BINDINGS)
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("claude:two");

    assert_eq!(
        start_in(&mut variables, &stop, &CheckoutFacts::default()),
        (BindingStart::Accepted, true)
    );
    stop.event_type = HookEventType::AfterTool;
    stop.data.insert("tool_output".into(), json!("stopped"));
    assert!(complete_in(&mut variables, &stop));
    assert_eq!(variables[BINDINGS]["claude:one"]["pending"], false);
}

#[test]
fn task_binding_denial_completes_only_its_exact_pending_call() {
    let seeded = state(json!({"task_tool_bindings": {
        "claude:denied": {"pending": true, "background": false, "task_id": "leaf"},
        "claude:running": {"pending": true, "background": true, "aliases": ["claude:aliased"]},
        "claude:lost": {"pending": true, "abandoned": true},
        "claude:done": {"pending": false, "background": false},
        "codex:aliased": {"pending": true},
        "claude:broken": "denied"
    }}));
    for id in ["aliased", "lost", "done", "broken", "absent", ""] {
        let mut variables = seeded.clone();
        assert!(!complete_denied(&mut variables, "claude", id), "{id}");
        assert_eq!(variables, seeded, "{id}");
    }

    let mut variables = seeded.clone();
    assert!(complete_denied(&mut variables, "claude", "denied"));
    let mut expected = seeded;
    expected[BINDINGS]["claude:denied"]["pending"] = json!(false);
    assert_eq!(variables, expected);
}

fn turn_facts() -> CheckoutFacts {
    CheckoutFacts {
        roots: state(json!({"/parent": "parent", "/owned": "owned", "/outside": "other"})),
        selected_lineage: BTreeSet::from(["leaf".into(), "parent".into()]),
    }
}

#[test]
fn task_turn_begin_records_a_codex_turn_with_its_selection_and_checkouts() {
    let mut turn = hook(HookEventType::BeforeAgent, json!({"turn_id": "turn-1"}));
    turn.timestamp = OffsetDateTime::UNIX_EPOCH + time::Duration::milliseconds(1500);
    let mut variables = state(json!({
        "claimed_tasks": {"leaf": {}, "owned": {}},
        "task_selection_history": [
            {"epoch": "1969-12-31T23:59:59+00:00", "task_id": "owned"},
            {"epoch": "1970-01-01T00:00:01+00:00", "task_id": "leaf"}
        ],
        "unrelated": true
    }));

    assert!(begin_turn_in(&mut variables, &turn, &turn_facts()));
    assert_eq!(
        variables[TURN],
        json!({
            "turn_id": "turn-1", "started_at": 1.5, "selection_count": 2,
            "checkout_tasks": variables[TURN]["checkout_tasks"]
        })
    );
    assert_eq!(
        shared_map(&variables, &variables[TURN]),
        &json!({"/parent": "leaf", "/owned": "owned", "/outside": null})
    );
    assert_eq!(variables["unrelated"], true);
}

#[test]
fn task_turn_begin_counts_selections_without_a_current_one() {
    let turn = hook(HookEventType::BeforeAgent, json!({"turn_id": "turn-2"}));
    let mut variables = state(json!({"claimed_tasks": {"owned": {}}}));
    let facts = CheckoutFacts {
        roots: state(json!({"/owned": "owned", "/outside": "other"})),
        selected_lineage: BTreeSet::new(),
    };

    assert!(begin_turn_in(&mut variables, &turn, &facts));
    assert_eq!(
        variables[TURN],
        json!({
            "turn_id": "turn-2", "started_at": 0.0, "selection_count": 0,
            "checkout_tasks": variables[TURN]["checkout_tasks"]
        })
    );
    assert_eq!(
        shared_map(&variables, &variables[TURN]),
        &json!({"/owned": "owned", "/outside": null})
    );
}

#[test]
fn task_turn_begin_skips_other_providers_and_falsy_turn_ids() {
    let mut claude = hook(HookEventType::BeforeAgent, json!({"turn_id": "turn-1"}));
    claude.source = SessionSource::Claude;
    let unset = hook(HookEventType::BeforeAgent, json!({}));
    let empty = hook(HookEventType::BeforeAgent, json!({"turn_id": ""}));
    let null = hook(HookEventType::BeforeAgent, json!({"turn_id": null}));
    let seeded = state(json!({"claimed_tasks": {"owned": {}}}));

    for event in [&claude, &unset, &empty, &null] {
        let mut variables = seeded.clone();
        assert!(!begin_turn_in(&mut variables, event, &turn_facts()));
        assert_eq!(variables, seeded);
    }
}
