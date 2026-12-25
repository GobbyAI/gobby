use gobby_workflows::condition::HelperError;
use gobby_workflows::definitions::{
    DefinitionsUnavailable, Delivery, RuleDefinitionBody, RuleTriggerEvent,
};
use gobby_workflows::event::HookDecision;
use serde_json::{Map, Value, json};

#[path = "support/rule_cases.rs"]
mod rule_cases;
use rule_cases::*;

#[tokio::test]
async fn deferred_proxy_hooks_preserve_selected_rule_and_effect_order() {
    let first = row(
        1,
        "fixture-first",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "proxy_hook", "handler": "fixture-alpha", "tools": ["fixture-tool"]},
            {"type": "proxy_hook", "handler": "fixture-other-tool", "tools": ["fixture-other"]},
            {"type": "proxy_hook", "handler": "fixture-false", "when": "False"},
            {"type": "proxy_hook", "handler": "fixture-beta", "when": "True"}
        ]}),
    );
    let second = row(
        2,
        "fixture-second",
        20,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "proxy_hook", "handler": "fixture-gamma"}
        ]}),
    );
    let first_body = RuleDefinitionBody::parse(first.definition.as_ref().unwrap()).unwrap();
    let second_body = RuleDefinitionBody::parse(second.definition.as_ref().unwrap()).unwrap();
    let expected = vec![
        DeferredProxyHook {
            rule_id: first.id,
            rule_name: first.name.clone(),
            effect: first_body.effects[0].clone(),
        },
        DeferredProxyHook {
            rule_id: first.id,
            rule_name: first.name.clone(),
            effect: first_body.effects[3].clone(),
        },
        DeferredProxyHook {
            rule_id: second.id,
            rule_name: second.name.clone(),
            effect: second_body.effects[0].clone(),
        },
    ];
    let mut repo = Repository::new(vec![second, first]);
    let input = PassInput {
        data: Map::from_iter([("tool_name".into(), json!("fixture-tool"))]),
        ..PassInput::default()
    };
    let result = subject().evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(result.proxy_hooks, expected);
    assert!(result.response.modified_input.is_none());
    assert!(result.eager_changes.is_empty());
}

#[tokio::test]
async fn deferred_proxy_hooks_keep_block_siblings_and_skip_later_rules() {
    let blocking = row(
        1,
        "fixture-blocking",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "block", "reason": "Fixture denial"},
            {"type": "proxy_hook", "handler": "fixture-sibling"}
        ]}),
    );
    let body = RuleDefinitionBody::parse(blocking.definition.as_ref().unwrap()).unwrap();
    let expected = DeferredProxyHook {
        rule_id: blocking.id,
        rule_name: blocking.name.clone(),
        effect: body.effects[1].clone(),
    };
    let mut repo = Repository::new(vec![
        blocking,
        row(
            2,
            "fixture-later",
            20,
            None,
            json!({"event": "before_tool", "effects": [
                {"type": "proxy_hook", "handler": "fixture-suppressed"}
            ]}),
        ),
    ]);
    let result = subject()
        .evaluate(&mut repo, &PassInput::default())
        .await
        .unwrap();
    assert_eq!(result.outcome, Outcome::Block);
    assert_eq!(result.proxy_hooks, vec![expected]);
}

#[tokio::test]
async fn cache_reloads_before_reuse_and_counts_bad_rows() {
    let mut driver = subject();
    let mut valid = block("Sample {{ label }}");
    valid["when"] = json!("True");
    valid["effects"][0]["command_pattern"] = json!("^sample$");
    let mut bad = block("Invalid pattern");
    bad["effects"][0]["command_pattern"] = json!("[");
    let mut repo = Repository::new(vec![
        row(1, "fixture-one", 10, None, valid.clone()),
        row(2, "fixture-bad", 20, None, bad),
    ]);
    let input = PassInput::default();
    let first = driver.load(&mut repo, &input).await.unwrap();
    assert_eq!(first.compiled.rules, 1, "one valid compiled rule");
    assert_eq!(first.revision, repo.revision.as_ref().ok().copied());
    assert_eq!(first.loaded, ids(&[1]));
    assert_eq!(first.compiled.conditions, 1);
    assert_eq!(first.compiled.patterns, 1);
    assert_eq!(first.compiled.templates, 1);
    assert_eq!(first.invalid, 1);
    assert_eq!(first.diagnostics.len(), 1);
    assert!(first.diagnostics[0].contains("fixture-bad"));
    assert_eq!(repo.reads.revisions, 1);
    assert_eq!(repo.reads.loads, [(input.event, None)]);

    let hit = driver.load(&mut repo, &input).await.unwrap();
    assert_eq!(hit.revision, first.revision);
    assert_eq!(hit.loaded, first.loaded);
    assert_eq!(hit.compiled, CompileCounts::default());
    assert_eq!(hit.invalid, 1);
    assert!(
        hit.diagnostics.is_empty(),
        "diagnostic emitted once per revision"
    );
    assert_eq!(repo.reads.revisions, 2);
    assert_eq!(repo.reads.loads.len(), 1);

    repo.revision = Ok(Revisions {
        rules: 1,
        agents: 3,
        step_workflows: 3,
    });
    repo.rows[0] = row(3, "fixture-new", 10, None, valid);
    let changed = driver.load(&mut repo, &input).await.unwrap();
    assert_eq!(changed.revision, repo.revision.as_ref().ok().copied());
    assert_eq!(changed.loaded, ids(&[3]));
    assert_eq!(changed.compiled.rules, 1);
    assert_eq!(changed.diagnostics.len(), 1);
    assert_eq!(repo.reads.loads.len(), 2);

    repo.revision = Err(DefinitionsUnavailable);
    assert_eq!(
        driver.load(&mut repo, &input).await,
        Err(PassError::DefinitionsUnavailable)
    );
    assert_eq!(repo.reads.loads.len(), 2);
    repo.revision = changed.revision.ok_or(DefinitionsUnavailable);
    let recovered = driver.load(&mut repo, &input).await.unwrap();
    assert_eq!(recovered.loaded, ids(&[3]));
    assert_eq!(
        repo.reads.loads.len(),
        3,
        "failed revision read invalidates cache"
    );
}

#[tokio::test]
async fn verbose_flag_pattern_is_refused_at_load_with_rule_and_flag() {
    let mut rows = Vec::new();
    for (id, name, pattern) in [
        (1, "fixture-global-x", "(?x) a b"),
        (2, "fixture-scoped-x", "(?x:a b)"),
    ] {
        let mut definition = block("Sample text");
        definition["effects"][0]["command_pattern"] = json!(pattern);
        rows.push(row(id, name, 10, None, definition));
    }
    let mut positive = block("Valid sample");
    positive["effects"][0]["command_pattern"] = json!("ab");
    rows.push(row(3, "fixture-positive", 20, None, positive));
    let mut repo = Repository::new(rows);
    let mut driver = subject();
    let input = PassInput::default();
    let first = driver.load(&mut repo, &input).await.unwrap();
    assert_eq!(first.invalid, 2);
    assert_eq!(first.loaded, ids(&[3]));
    for name in ["fixture-global-x", "fixture-scoped-x"] {
        assert!(
            first
                .diagnostics
                .iter()
                .any(|message| message.contains(name) && message.contains("verbose")),
            "diagnostic for {name}"
        );
    }
    let again = driver.load(&mut repo, &input).await.unwrap();
    assert_eq!(again.invalid, 2);
    assert!(again.diagnostics.is_empty());
    repo.revision = Ok(Revisions {
        rules: 2,
        agents: 2,
        step_workflows: 3,
    });
    let new_revision = driver.load(&mut repo, &input).await.unwrap();
    assert_eq!(new_revision.invalid, 2);
    assert_eq!(new_revision.diagnostics.len(), 2);
}

#[tokio::test]
async fn project_comes_only_from_verified_input() {
    let [own, other]: [_; 2] = ids(&[10, 20]).try_into().unwrap();
    let mut repo = Repository::new(vec![
        row(1, "fixture-global", 10, None, block("Global sample")),
        row(2, "fixture-own", 20, Some(own), block("Own sample")),
        row(3, "fixture-other", 30, Some(other), block("Other sample")),
    ]);
    let mut driver = subject();
    let global = PassInput::default();
    let global_result = driver.evaluate(&mut repo, &global).await.unwrap();
    assert_eq!(global_result.outcome, Outcome::Block);
    assert_eq!(global_result.matched, ids(&[1]));
    let project = PassInput {
        project: PassProject::Resolved {
            project_id: own,
            source: "fixture resolver".into(),
        },
        ..PassInput::default()
    };
    let result = driver.evaluate(&mut repo, &project).await.unwrap();
    assert_eq!(result.outcome, Outcome::Block);
    assert_eq!(result.matched, ids(&[1, 2]));
    let mut payload_variant = project.clone();
    payload_variant
        .data
        .insert("project_id".into(), json!(other.to_string()));
    assert_eq!(
        driver.evaluate(&mut repo, &payload_variant).await.unwrap(),
        result
    );
    assert_eq!(
        repo.reads.loads,
        [
            (global.event, None),
            (
                project.event,
                match project.project {
                    PassProject::Resolved { project_id, .. } => Some(project_id),
                    PassProject::GlobalOnly => None,
                }
            )
        ]
    );
}

#[tokio::test]
async fn audience_matches_python_three_branches() {
    for (audience, declared, agent, spawned, expected) in [
        (
            "fixture-audience",
            Some("fixture-audience"),
            Some("fixture-agent"),
            false,
            true,
        ),
        (
            "fixture-audience",
            None,
            Some("fixture-audience"),
            true,
            true,
        ),
        ("autonomous", None, Some("fixture-agent"), true, true),
        ("interactive", None, None, false, true),
        ("interactive", None, Some("default"), false, true),
        ("autonomous", None, Some("fixture-agent"), false, false),
        ("interactive", None, Some("fixture-agent"), true, false),
    ] {
        let mut definition = block("Audience sample");
        definition["audience"] = json!(audience);
        let mut repo = Repository::new(vec![row(1, "fixture-audience-rule", 10, None, definition)]);
        let mut input = PassInput {
            is_spawned_agent: spawned,
            ..PassInput::default()
        };
        for (key, value) in [("_audience", declared), ("_agent_type", agent)] {
            if let Some(value) = value {
                input.variables.insert(key.into(), json!(value));
            }
        }
        let result = subject().evaluate(&mut repo, &input).await.unwrap();
        assert_eq!(
            result.outcome == Outcome::Block,
            expected,
            "{audience}, {declared:?}, {agent:?}, {}",
            input.is_spawned_agent
        );
        assert_eq!(result.matched, if expected { ids(&[1]) } else { vec![] });
    }
}

#[tokio::test]
async fn effect_when_keeps_block_on_error_and_matches_python() {
    // Synthetic conditions only; no command execution or hostile payload.
    for (event, helper_error) in [
        ("before_tool", HelperError::Exception),
        ("turn_start", HelperError::Exception),
    ] {
        let definition = json!({"event": event, "effects": [{"type": "block", "reason": "Sample condition", "when": "fixture_read()"}]});
        let mut repo = Repository::new(vec![row(1, "fixture-condition", 10, None, definition)]);
        let input = PassInput {
            event: RuleTriggerEvent::from_wire(event).unwrap(),
            helper_error: Some(helper_error),
            ..PassInput::default()
        };
        let result = subject().evaluate(&mut repo, &input).await.unwrap();
        assert_eq!(
            result.outcome,
            Outcome::Block,
            "{event} retains block on helper error"
        );
        assert!(
            result
                .response
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("fixture-condition")
                    && reason.contains("Sample condition"))
        );
    }
    let definition = json!({"event": "turn_start", "effects": [{"type": "set_variable", "variable": "sample_value", "value": 3, "when": "fixture_read()"}]});
    let mut repo = Repository::new(vec![row(1, "fixture-variable", 10, None, definition)]);
    let mut input = PassInput {
        event: RuleTriggerEvent::TurnStart,
        helper_error: Some(HelperError::Exception),
        ..PassInput::default()
    };
    let mut driver = subject();
    let result = driver.evaluate(&mut repo, &input).await.unwrap();
    assert!(
        result.eager_changes.is_empty(),
        "non-block effect skipped on error"
    );
    input.helper_error = Some(HelperError::Deadline);
    assert_eq!(
        driver.evaluate(&mut repo, &input).await,
        Err(PassError::DeadlineExceeded)
    );

    for (condition, expected) in [("True", true), ("False", false)] {
        let definition = json!({"event": "before_tool", "effects": [{"type": "block", "reason": "Sample condition", "when": condition}]});
        let mut repo = Repository::new(vec![row(1, "fixture-boolean", 10, None, definition)]);
        let result = subject()
            .evaluate(&mut repo, &PassInput::default())
            .await
            .unwrap();
        assert_eq!(result.outcome == Outcome::Block, expected, "{condition}");
    }
}

#[tokio::test]
async fn scoped_selection_and_policy_errors_match_python() {
    let mut included = block("Included sample");
    included["agent_scope"] = json!(["*"]);
    let mut excluded = block("Excluded sample");
    excluded["agent_scope"] = json!(["*", "!fixture-agent"]);
    let mut helper = block("Flagged sample");
    helper["when"] = json!("fixture_read()");
    let mut repo = Repository::new(vec![
        row(1, "fixture-included", 20, None, included),
        row(2, "fixture-excluded", 5, None, excluded),
        row(3, "fixture-helper", 10, None, helper),
    ]);
    let input = PassInput {
        variables: Map::from_iter([
            ("_agent_type".into(), json!("fixture-agent")),
            ("sample_value".into(), json!(7)),
        ]),
        helper_error: Some(HelperError::Exception),
        ..PassInput::default()
    };
    let result = subject().evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(result.outcome, Outcome::Block);
    assert_eq!(result.matched, ids(&[3, 1]));
    assert!(result.eager_changes.is_empty());
    assert_eq!(input.variables["sample_value"], json!(7));

    let mut definition = block("Classified sample");
    definition["when"] = json!("is_operator_tool('fixture-tool')");
    let mut repo = Repository::new(vec![row(1, "fixture-tool-rule", 10, None, definition)]);
    let mut input = PassInput {
        tool_classes: vec!["fixture-tool".into()],
        ..PassInput::default()
    };
    let mut driver = subject();
    assert_eq!(
        driver.evaluate(&mut repo, &input).await.unwrap().outcome,
        Outcome::Block
    );
    input.tool_classes.clear();
    assert_ne!(
        driver.evaluate(&mut repo, &input).await.unwrap().outcome,
        Outcome::Block
    );
}

#[tokio::test]
async fn response_and_effect_plan_preserve_aggregation_and_fields() {
    let definition = json!({"event": "before_tool", "effects": [
        {"type": "set_variable", "variable": "sample_count", "value": 2},
        {"type": "set_display_content", "template": "Display sample"},
        {"type": "set_watch_paths", "watch_paths": ["sample.txt"]},
        {"type": "set_worktree_path", "worktree_path": "sample-tree"},
        {"type": "set_retry", "retry": true},
        {"type": "set_elicitation", "elicitation_action": "accept", "elicitation_content": {"message": "Sample"}},
        {"type": "rewrite_input", "input_updates": {"label": "updated"}},
        {"type": "set_permission_response", "permission_decision": "deny"}
    ]});
    let mut repo = Repository::new(vec![row(1, "fixture-effects", 10, None, definition)]);
    let input = PassInput::default();
    let result = subject().evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(result.eager_changes.get("sample_count"), Some(&json!(2)));
    assert_eq!(
        result.response.display_content.as_deref(),
        Some("Display sample")
    );
    assert_eq!(
        result.response.modified_input,
        Some(Map::from_iter([("label".into(), json!("updated"))]))
    );
    assert_eq!(result.response.watch_paths, Some(vec!["sample.txt".into()]));
    assert_eq!(
        result.response.worktree_path.as_deref(),
        Some("sample-tree")
    );
    assert!(result.response.retry);
    assert_eq!(
        result.response.elicitation_action,
        Some(gobby_workflows::definitions::ElicitationAction::Accept)
    );
    assert_eq!(
        result
            .response
            .elicitation_content
            .as_ref()
            .and_then(|content| content.get("message")),
        Some(&json!("Sample"))
    );
    assert_eq!(
        result.response.permission_decision,
        Some(gobby_workflows::definitions::PermissionDecision::Deny)
    );
    assert_eq!(result.audit_order, ids(&[1]));

    let mut empty = Repository::new(vec![]);
    let result = subject().evaluate(&mut empty, &input).await.unwrap();
    assert_eq!(result.outcome, Outcome::ZeroMatch);
    assert_eq!(result.response.decision, HookDecision::Allow);

    let mut allow = Repository::new(vec![
        row(
            1,
            "fixture-context-later",
            20,
            None,
            json!({"event":"before_tool", "effects":[{"type":"inject_context", "template":"Second sample"}]}),
        ),
        row(
            2,
            "fixture-context-first",
            10,
            None,
            json!({"event":"before_tool", "effects":[{"type":"inject_context", "template":"First sample"}]}),
        ),
    ]);
    let result = subject().evaluate(&mut allow, &input).await.unwrap();
    assert_eq!(result.outcome, Outcome::MatchedAllow);
    assert_eq!(result.matched, ids(&[2, 1]));
    assert_eq!(result.audit_order, ids(&[2, 1]));
    let context = result
        .response
        .context
        .as_deref()
        .expect("aggregated context");
    assert!(context.find("First sample").unwrap() < context.find("Second sample").unwrap());

    let mut mutate = Repository::new(vec![row(
        1,
        "fixture-update",
        10,
        None,
        json!({"event": "before_tool", "effects": [{"type": "rewrite_input", "input_updates": {"label": "updated"}}]}),
    )]);
    let result = subject().evaluate(&mut mutate, &input).await.unwrap();
    assert_eq!(result.outcome, Outcome::Mutating);
    assert_eq!(
        result
            .response
            .modified_input
            .as_ref()
            .and_then(|values| values.get("label")),
        Some(&Value::from("updated"))
    );
}

#[tokio::test]
async fn rule_template_awaits_a_helper_using_current_pass_state() {
    let mut repo = Repository::new(vec![row(
        1,
        "fixture-template-host",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "set_variable", "variable": "fixture_status", "value": "ready"},
            {"type": "set_display_content", "template": "Status: {{ fixture_read_current('fixture_status') }}"}
        ]}),
    )]);
    let result = subject()
        .evaluate(&mut repo, &PassInput::default())
        .await
        .expect("fixture pass");
    assert_eq!(
        result.response.display_content.as_deref(),
        Some("Status: ready")
    );
}

#[tokio::test]
async fn complete_assistant_value_reaches_observational_rule() {
    let mut repo = Repository::new(vec![row(
        1,
        "fixture-note",
        10,
        None,
        json!({"event": "turn_end", "when": "assistant_response_matches_any(['Final sample note']) != None",
            "effects": [{"type": "set_variable", "variable": "sample_note_seen", "value": true}]}),
    )]);
    let text = "An ordinary sample paragraph. ".repeat(512);
    let mut input = PassInput {
        event: RuleTriggerEvent::TurnEnd,
        data: Map::from_iter([("response".into(), json!(format!("{text}Final sample note")))]),
        ..PassInput::default()
    };
    let mut driver = subject();
    let result = driver.evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(
        result.eager_changes.get("sample_note_seen"),
        Some(&json!(true))
    );

    input.data.insert("response".into(), json!(text));
    let result = driver.evaluate(&mut repo, &input).await.unwrap();
    assert!(!result.eager_changes.contains_key("sample_note_seen"));
}

#[tokio::test]
async fn invalid_block_pattern_is_reported_and_keeps_policy_active() {
    let mut definition = block("Invalid sample configuration");
    definition["effects"][0]["command_pattern"] = json!("[");
    let mut repo = Repository::new(vec![row(1, "fixture-invalid", 10, None, definition)]);
    let input = PassInput {
        data: Map::from_iter([
            ("tool_name".into(), json!("Bash")),
            ("tool_input".into(), json!({"command": "echo sample"})),
        ]),
        ..PassInput::default()
    };
    let mut driver = subject();
    let report = driver.load(&mut repo, &input).await.unwrap();
    assert_eq!(report.invalid, 1);
    assert!(report.diagnostics.iter().any(|message| {
        message.contains("fixture-invalid") && message.to_lowercase().contains("pattern")
    }));
    let result = driver.evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(result.outcome, Outcome::Block);
    assert!(
        result
            .response
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("fixture-invalid"))
    );

    let mut empty = Repository::new(vec![]);
    assert_eq!(
        subject()
            .evaluate(&mut empty, &input)
            .await
            .unwrap()
            .outcome,
        Outcome::ZeroMatch
    );
}

#[tokio::test]
async fn invalid_optional_policy_pattern_cannot_grant_authorization() {
    let mut definition = block("Sample policy");
    definition["effects"][0]["command_pattern"] = json!("sample");
    let input = PassInput {
        data: Map::from_iter([
            ("tool_name".into(), json!("Bash")),
            ("tool_input".into(), json!({"command": "echo sample"})),
        ]),
        ..PassInput::default()
    };
    let mut valid = Repository::new(vec![row(1, "fixture-policy", 10, None, definition.clone())]);
    let mut driver = subject();
    assert_eq!(
        driver.evaluate(&mut valid, &input).await.unwrap().outcome,
        Outcome::Block
    );

    definition["effects"][0]["command_not_pattern"] = json!("[");
    let mut invalid = Repository::new(vec![row(1, "fixture-policy", 10, None, definition)]);
    let mut driver = subject();
    let report = driver.load(&mut invalid, &input).await.unwrap();
    assert_eq!(report.invalid, 1);
    assert_eq!(
        driver.evaluate(&mut invalid, &input).await.unwrap().outcome,
        Outcome::Block
    );
}

#[tokio::test]
async fn caller_metadata_reaches_observational_rule() {
    let mut repo = Repository::new(vec![row(
        1,
        "fixture-metadata",
        10,
        None,
        json!({"event": "turn_end", "when": "event.metadata.sample_label == 'sample'",
            "effects": [{"type": "set_variable", "variable": "sample_label_seen", "value": true}]}),
    )]);
    let mut input = PassInput {
        event: RuleTriggerEvent::TurnEnd,
        metadata: Map::from_iter([("sample_label".into(), json!("sample"))]),
        ..PassInput::default()
    };
    let mut driver = subject();
    let result = driver.evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(
        result.eager_changes.get("sample_label_seen"),
        Some(&json!(true))
    );
    input.metadata.insert("sample_label".into(), json!("other"));
    let result = driver.evaluate(&mut repo, &input).await.unwrap();
    assert!(!result.eager_changes.contains_key("sample_label_seen"));
}

#[tokio::test]
async fn a_tool_rule_can_guard_on_boolean_cli_origin() {
    let guard = "event.metadata.get('_cli_internal_request') is not True";
    for event in ["before_tool", "after_tool", "turn_start"] {
        let mut repo = Repository::new(vec![row(
            1,
            "fixture-origin-observer",
            10,
            None,
            json!({"event": event, "when": if event == "turn_start" { "True" } else { guard },
                "effects": [{"type": "set_variable", "variable": "origin_observed", "value": true}]}),
        )]);
        let mut driver = subject();
        for marker in [
            None,
            Some(json!(false)),
            Some(json!("true")),
            Some(json!(true)),
        ] {
            let applies = event == "turn_start" || marker != Some(json!(true));
            let metadata = marker
                .into_iter()
                .map(|value| ("_cli_internal_request".into(), value))
                .collect();
            let input = PassInput {
                event: RuleTriggerEvent::from_wire(event).unwrap(),
                metadata,
                ..PassInput::default()
            };
            let result = driver.evaluate(&mut repo, &input).await.unwrap();
            assert_eq!(
                result.eager_changes.get("origin_observed"),
                applies.then_some(&json!(true)),
                "{event}: {:?}",
                input.metadata,
            );
        }
    }
    let guarded = json!({"event": "before_tool", "when": guard,
        "effects": [{"type": "block", "reason": "Guarded deny"}]});
    let unrelated = json!({"event": "before_tool",
        "effects": [{"type": "block", "reason": "Unrelated deny"}]});
    let mut repo = Repository::new(vec![
        row(1, "fixture-guarded-deny", 10, None, guarded),
        row(2, "fixture-unrelated-deny", 20, None, unrelated),
    ]);
    let input = PassInput {
        event: RuleTriggerEvent::from_wire("before_tool").unwrap(),
        metadata: Map::from_iter([("_cli_internal_request".into(), json!(true))]),
        ..PassInput::default()
    };
    let result = subject().evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(result.outcome, Outcome::Block);
    let reason = result.response.reason.as_deref().unwrap();
    assert!(reason.contains("Unrelated deny") && !reason.contains("Guarded deny"));
}

#[tokio::test]
async fn invalid_policy_diagnostic_names_rule_and_reason() {
    let mut definition = block("Malformed sample configuration");
    definition["effects"][0]["command_pattern"] = json!("(");
    let mut repo = Repository::new(vec![row(1, "fixture-malformed", 10, None, definition)]);
    let report = subject()
        .load(&mut repo, &PassInput::default())
        .await
        .unwrap();
    assert!(report.diagnostics.iter().any(|message| {
        message.contains("fixture-malformed") && message.to_lowercase().contains("pattern")
    }));
    assert_eq!(report.invalid, 1);

    let mut definition = block("Valid sample configuration");
    definition["effects"][0]["command_pattern"] = json!("sample");
    let mut repo = Repository::new(vec![row(1, "fixture-valid", 10, None, definition)]);
    let report = subject()
        .load(&mut repo, &PassInput::default())
        .await
        .unwrap();
    assert_eq!(report.invalid, 0);
    assert!(report.diagnostics.is_empty());
}

#[tokio::test]
async fn canonical_and_provider_input_values_reach_same_observational_rule() {
    let definition = json!({"event": "before_tool", "when": "tool_input.label == 'sample'",
        "effects": [{"type": "set_variable", "variable": "sample_seen", "value": true}]});
    let mut repo = Repository::new(vec![row(1, "fixture-observational", 10, None, definition)]);
    let mut input = PassInput {
        data: Map::from_iter([
            ("tool_name".into(), json!("fixture-tool")),
            ("tool_input".into(), json!({"label": "sample"})),
        ]),
        ..PassInput::default()
    };
    let mut driver = subject();
    let canonical = driver.evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(
        canonical.eager_changes.get("sample_seen"),
        Some(&json!(true))
    );

    input.data = Map::from_iter([
        ("function_name".into(), json!("fixture-tool")),
        ("toolArgs".into(), json!({"label": "sample"})),
    ]);
    let provider = driver.evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(provider.eager_changes, canonical.eager_changes);

    input
        .data
        .insert("toolArgs".into(), json!({"label": "other"}));
    let other = driver.evaluate(&mut repo, &input).await.unwrap();
    assert!(!other.eager_changes.contains_key("sample_seen"));
}

#[tokio::test]
async fn declared_match_field_roundtrips_without_selection_semantics() {
    let definition = json!({"event": "turn_end", "match": {"sample_label": "declared"},
        "effects": [{"type": "set_variable", "variable": "sample_seen", "value": true}]});
    let parsed = RuleDefinitionBody::parse(&definition).unwrap();
    assert_eq!(parsed.normalized["match"], definition["match"]);
    assert_eq!(
        parsed
            .match_
            .as_ref()
            .and_then(|value| value.get("sample_label")),
        Some(&json!("declared"))
    );

    let mut repo = Repository::new(vec![row(1, "fixture-roundtrip", 10, None, definition)]);
    let input = PassInput {
        event: RuleTriggerEvent::TurnEnd,
        data: Map::from_iter([("sample_label".into(), json!("other"))]),
        ..PassInput::default()
    };
    let result = subject().evaluate(&mut repo, &input).await.unwrap();
    assert_eq!(result.eager_changes.get("sample_seen"), Some(&json!(true)));
}

// Fill red (ruling 4fd24de1): a blocking pass reports its gates. The deferred gate carries
// its effect's delivery metadata and the combined condition (evaluation.py:799-807;
// block_audit.py:25-31).
#[tokio::test]
async fn deferred_block_gate_carries_its_effect_metadata() {
    let definition = json!({"event": "before_tool", "when": "True", "effects": [{
        "type": "block",
        "reason": "Deferred sample",
        "when": "tool_input.label != 'sample'",
        "acknowledge_variable": "sample_ack",
        "delivery": "on_receipt",
        "recovery_when": "True"
    }]});
    let mut repo = Repository::new(vec![row(1, "fixture-deferred", 10, None, definition)]);
    let result = subject()
        .evaluate(&mut repo, &PassInput::default())
        .await
        .unwrap();
    assert_eq!(result.outcome, Outcome::Block);
    assert_eq!(
        result.gates,
        vec![BlockGate {
            rule_name: "fixture-deferred".to_owned(),
            reason: "Deferred sample".to_owned(),
            condition: Some(json!({"rule": "True", "effect": "tool_input.label != 'sample'"})),
            acknowledge_variable: Some("sample_ack".to_owned()),
            delivery: Delivery::OnReceipt,
            recovery_when: Some("True".to_owned()),
            retry_limit: false,
        }]
    );
}

// A `retry_limit` rule runs only in its own before-tool lane (core.py:296-304), so the full
// pass leaves it out (core.py:783 replays the same filtered rules).
#[tokio::test]
async fn full_pass_leaves_retry_limit_rules_to_their_lane() {
    let retry = json!({"event": "before_tool", "retry_limit": true, "effects": [{
        "type": "block",
        "reason": "Retry sample"
    }]});
    let mut repo = Repository::new(vec![
        row(1, "fixture-retry", 10, None, retry),
        row(2, "fixture-ordinary", 20, None, block("Ordinary sample")),
    ]);
    let result = subject()
        .evaluate(&mut repo, &PassInput::default())
        .await
        .unwrap();
    let provenance: Vec<_> = result
        .gates
        .iter()
        .map(|gate| (gate.rule_name.as_str(), gate.retry_limit))
        .collect();
    assert_eq!(provenance, [("fixture-ordinary", false)]);
}

// Fill red (ruling 4fd24de1): once a gate is set, a later rule's inline gate carries no
// delivery metadata (evaluation.py:778-783).
#[tokio::test]
async fn later_inline_gate_carries_no_delivery_metadata() {
    let inline = json!({"event": "before_tool", "effects": [{
        "type": "block",
        "reason": "Inline sample",
        "when": "True",
        "acknowledge_variable": "inline_ack",
        "delivery": "on_receipt",
        "recovery_when": "True"
    }]});
    let mut repo = Repository::new(vec![
        row(1, "fixture-first", 10, None, block("First sample")),
        row(2, "fixture-inline", 20, None, inline),
    ]);
    let result = subject()
        .evaluate(&mut repo, &PassInput::default())
        .await
        .unwrap();
    assert_eq!(result.outcome, Outcome::Block);
    assert_eq!(
        result.gates,
        vec![
            BlockGate {
                rule_name: "fixture-first".to_owned(),
                reason: "First sample".to_owned(),
                condition: None,
                acknowledge_variable: None,
                delivery: Delivery::Eager,
                recovery_when: None,
                retry_limit: false,
            },
            BlockGate {
                rule_name: "fixture-inline".to_owned(),
                reason: "Inline sample".to_owned(),
                condition: Some(json!("True")),
                acknowledge_variable: None,
                delivery: Delivery::Eager,
                recovery_when: None,
                retry_limit: false,
            },
        ]
    );
}

#[tokio::test]
async fn configured_tool_scope_reaches_the_typed_pass_result() {
    let rule = row(
        1,
        "fixture-scope-restriction",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "set_tool_scope", "scope": "restrict", "tools": ["fixture-tool"]}
        ]}),
    );
    let mut repo = Repository::new(vec![rule]);
    let input = PassInput {
        data: Map::from_iter([("tool_name".into(), json!("fixture-tool"))]),
        ..PassInput::default()
    };

    let result = subject().evaluate(&mut repo, &input).await.unwrap();

    assert_eq!(result.tool_scope, Some(ToolScope::Restrict));
}

#[tokio::test]
async fn tool_scope_classification_preserves_default_and_restriction() {
    let bounded = json!({"type": "set_tool_scope", "scope": "visible_global"});
    let restriction = json!({"type": "set_tool_scope", "scope": "restrict"});
    let cases = [
        (
            "ordinary effect",
            vec![json!({"type": "inject_context", "template": "fixture"})],
            None,
        ),
        (
            "bounded scope",
            vec![bounded.clone()],
            Some(ToolScope::VisibleGlobal),
        ),
        (
            "restriction first",
            vec![restriction.clone(), bounded.clone()],
            Some(ToolScope::Restrict),
        ),
        (
            "restriction last",
            vec![bounded.clone(), restriction],
            Some(ToolScope::Restrict),
        ),
        (
            "blocked pass",
            vec![
                bounded,
                json!({"type": "block", "reason": "fixture denial"}),
            ],
            None,
        ),
        (
            "unmatched condition",
            vec![json!({"type": "set_tool_scope", "scope": "restrict", "when": "False"})],
            None,
        ),
    ];

    for (label, effects, expected) in cases {
        let rule = row(
            1,
            "fixture-scope",
            10,
            None,
            json!({"event": "before_tool", "effects": effects}),
        );
        let mut repo = Repository::new(vec![rule]);
        let result = subject()
            .evaluate(&mut repo, &PassInput::default())
            .await
            .unwrap();

        assert_eq!(result.tool_scope, expected, "{label}");
    }
}

/// An ordinary rule may not write the prompt and found-work state the turn-end checks trust.
#[tokio::test]
async fn an_ordinary_rule_cannot_write_turn_end_state() {
    let mut repo = Repository::new(vec![row(
        1,
        "fixture-turn-end-state",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "set_variable", "variable": "_current_user_prompt", "value": "fixture"},
            {"type": "set_variable", "variable": "_found_work_deferred_tasks", "value": ["#1"]},
            {"type": "set_variable", "variable": "_found_work_gate_armed_at", "value": "fixture"},
            {"type": "set_variable", "variable": "fixture_permitted", "value": true}
        ]}),
    )]);

    let result = subject()
        .evaluate(&mut repo, &PassInput::default())
        .await
        .unwrap();

    assert_eq!(
        Value::Object(result.eager_changes),
        json!({"fixture_permitted": true})
    );
}

/// Only a rule from an installed source may write the project policy.
#[tokio::test]
async fn only_an_installed_rule_writes_the_project_policy() {
    for (source, written) in [
        ("installed", json!({"project_policy": {"fixture": true}})),
        ("fixture-other", json!({})),
    ] {
        let mut rule = row(
            1,
            "fixture-policy",
            10,
            None,
            json!({"event": "before_tool", "effects": [
                {"type": "set_variable", "variable": "project_policy", "value": {"fixture": true}}
            ]}),
        );
        rule.source = source.to_owned();

        let result = subject()
            .evaluate(&mut Repository::new(vec![rule]), &PassInput::default())
            .await
            .unwrap();

        assert_eq!(Value::Object(result.eager_changes), written, "{source}");
    }
}

/// An ordinary rule may not write the ledgers that decide who owns an edit.
#[tokio::test]
async fn an_ordinary_rule_cannot_write_the_edit_ledgers() {
    let mut effects: Vec<_> = [
        "task_edited_checkout_hashes",
        "task_edited_checkout_times",
        "task_live_edit_starts",
        "task_edited_file_times",
        "task_edited_file_checkouts_history",
        "task_edited_file_checkouts_history_started_at",
        "session_edited_files",
        "task_edited_files",
    ]
    .iter()
    .map(|name| json!({"type": "set_variable", "variable": name, "value": {}}))
    .collect();
    effects.push(json!({"type": "set_variable", "variable": "fixture_permitted", "value": true}));
    let mut repo = Repository::new(vec![row(
        1,
        "fixture-edit-ledgers",
        10,
        None,
        json!({"event": "before_tool", "effects": effects}),
    )]);

    let result = subject()
        .evaluate(&mut repo, &PassInput::default())
        .await
        .unwrap();

    assert_eq!(
        Value::Object(result.eager_changes),
        json!({"fixture_permitted": true})
    );
}
