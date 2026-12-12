use std::cell::Cell;
#[cfg(not(windows))]
use std::io;
use std::path::Path;

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::Adapter;
use gobby_ingress::adapters::claude::ClaudeAdapter;
use gobby_ingress::envelope::AdapterDelivery;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Value, json};

use super::support::{event_expect_json, response_from_row, rows};

fn delivery(hook_type: &str, input_data: Value) -> AdapterDelivery<'_> {
    AdapterDelivery {
        source: "claude",
        hook_type,
        key: None,
        platform_session_id: None,
        enqueued_at: None,
        input_data,
    }
}

fn compare(mismatches: &mut Vec<String>, id: &str, actual: Option<Value>, expected: &Value) {
    if actual.as_ref() != Some(expected) {
        mismatches.push(format!("{id}: expected {expected}, got {actual:?}"));
    }
}

#[test]
fn claude_cases_replay_equal() {
    let mut mismatches = Vec::new();
    for row in rows("claude.json") {
        let hook = row.hook_type.as_deref().expect("recorded Claude hook type");
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let adapter = ClaudeAdapter::new(hook, EpochScope::Local, &mut checkout);
        let actual = match row.kind.as_str() {
            "inbound" => adapter
                .translate_to_hook_event(&delivery(hook, row.payload.expect("inbound payload")))
                .map(|event| event.as_ref().map(event_expect_json)),
            "outbound" => adapter
                .translate_from_hook_response(response_from_row(&row.raw))
                .map(|output| Some(json!({"output": output}))),
            kind => panic!("unexpected Claude row kind {kind:?}"),
        };
        match actual {
            Ok(value) => compare(&mut mismatches, &row.id, value, &row.expect),
            Err(error) => mismatches.push(format!("{}: {error}", row.id)),
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn claude_spill_expansion_requires_an_explicit_local_post_tool_reader() {
    let payload = rows("node_origin.json")
        .into_iter()
        .find(|row| row.id == "claude-node-spill-pointer")
        .expect("recorded Claude spill fixture")
        .payload
        .expect("recorded spill payload");
    let notice = payload.get("tool_response").expect("recorded notice");
    let expanded = json!("A bounded fixture result");

    for (hook, with_reader, expected, expected_reads) in [
        ("PostToolUse", false, notice, 0),
        ("PreToolUse", true, notice, 0),
        ("PostToolUse", true, &expanded, 1),
    ] {
        let reads = Cell::new(0);
        let reader = |_: &Path| {
            reads.set(reads.get() + 1);
            Ok("A bounded fixture result".to_owned())
        };
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let adapter = ClaudeAdapter::new(hook, EpochScope::Local, &mut checkout);
        let adapter = if with_reader {
            adapter.with_spill_reader(&reader)
        } else {
            adapter
        };
        let event = adapter
            .translate_to_hook_event(&delivery(hook, payload.clone()))
            .expect("translate Claude hook")
            .expect("Claude event dispatched");
        assert_eq!(event.data.get("tool_response"), Some(expected), "{hook}");
        assert_eq!(reads.get(), expected_reads, "{hook}");
    }
}

#[test]
fn claude_admitted_post_tool_kind_supplies_the_outcome() {
    for (hook, succeeded) in [("PostToolUse", true), ("PostToolUseFailure", false)] {
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let event = ClaudeAdapter::new(hook, EpochScope::Local, &mut checkout)
            .translate_to_hook_event(&delivery(
                hook,
                json!({
                    "tool_name": "Read",
                    "tool_response": "Fixture result",
                    "_tool_outcome_locked": null,
                    "_tool_outcome_trust": null,
                }),
            ))
            .expect("translate Claude post-tool hook")
            .expect("Claude event dispatched");
        assert!(!event.data.contains_key("_tool_outcome_locked"));
        assert_eq!(event.data["_tool_outcome_trust"], "provider_contract");
        assert_eq!(
            event.data["tool_outcome"]["provenance"],
            format!("claude.hook:{hook}")
        );
        assert_eq!(
            gobby_core::tool_outcomes::tool_outcome_from_data(&Value::Object(event.data))
                .succeeded(),
            Some(succeeded)
        );
        assert_eq!(event.metadata.get("is_failure"), Some(&json!(!succeeded)));
    }
}

#[test]
fn site_row_20_claude_node_skips_spill() {
    let hub = "7a1e2b3c-4d5e-4f60-8172-839405162738";
    let node = "0f1e2d3c-4b5a-4968-8776-655443322110";
    let remote = EpochScope::admit(Some(node), Some(node), Ok(hub)).expect("admit fixture node");
    let row = rows("node_origin.json")
        .into_iter()
        .find(|row| row.id == "claude-node-spill-pointer")
        .expect("recorded Claude spill fixture");
    let hook = row.hook_type.as_deref().expect("recorded spill hook");
    let reads = Cell::new(0);
    let reader = |path: &Path| {
        reads.set(reads.get() + 1);
        std::fs::read_to_string(path)
    };
    let mut mismatches = Vec::new();
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(remote, "/srv/app", &local, &mut backend);
    match ClaudeAdapter::new(hook, remote, &mut checkout)
        .with_spill_reader(&reader)
        .translate_to_hook_event(&delivery(
            hook,
            row.payload.expect("recorded spill payload"),
        )) {
        Ok(event) => compare(
            &mut mismatches,
            &row.id,
            event.as_ref().map(event_expect_json),
            &row.expect,
        ),
        Err(error) => mismatches.push(format!("{}: {error}", row.id)),
    }
    if reads.get() != 0 {
        mismatches.push(format!("{}: {} unexpected reads", row.id, reads.get()));
    }

    // The provider notice only admits slash-absolute paths.
    #[cfg(not(windows))]
    check_local_and_remote_spills(&mut mismatches, remote, hub);

    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[cfg(not(windows))]
fn check_local_and_remote_spills(mismatches: &mut Vec<String>, remote: EpochScope, hub: &str) {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SpillDirectory(PathBuf);

    impl Drop for SpillDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);
    let directory = loop {
        let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("gobby-claude-spill-{}-{id}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => break SpillDirectory(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("create Claude spill fixture directory: {error}"),
        }
    };
    let session = "fixture-session";
    let parent = directory.0.join(session).join("tool-results");
    fs::create_dir_all(&parent).expect("create fixture tool-results");
    let expanded = "actual local MCP output\n";
    let valid = parent.join("mcp-output.txt");
    let wrong_name = parent.join("other-output.txt");
    let wrong_suffix = parent.join("mcp-output.json");
    let missing = parent.join("mcp-missing.txt");
    let invalid_utf8 = parent.join("mcp-invalid.txt");
    for path in [&valid, &wrong_name, &wrong_suffix] {
        fs::write(path, expanded).expect("write real Claude spill fixture");
    }
    fs::write(&invalid_utf8, [0xff]).expect("write invalid UTF-8 spill fixture");

    for (id, scope, session_id, path, expected_reads, expected_output, expected_error) in [
        (
            "local expands",
            EpochScope::Local,
            session,
            &valid,
            1,
            Some(expanded),
            None,
        ),
        (
            "remote skips same path",
            remote,
            session,
            &valid,
            0,
            None,
            None,
        ),
        (
            "wrong session",
            EpochScope::Local,
            "different-session",
            &valid,
            0,
            None,
            None,
        ),
        (
            "wrong filename",
            EpochScope::Local,
            session,
            &wrong_name,
            0,
            None,
            None,
        ),
        (
            "wrong suffix",
            EpochScope::Local,
            session,
            &wrong_suffix,
            0,
            None,
            None,
        ),
        (
            "missing file",
            EpochScope::Local,
            session,
            &missing,
            1,
            None,
            None,
        ),
        (
            "invalid UTF-8",
            EpochScope::Local,
            session,
            &invalid_utf8,
            1,
            None,
            Some(io::ErrorKind::InvalidData),
        ),
        (
            "remote skips invalid UTF-8",
            remote,
            session,
            &invalid_utf8,
            0,
            None,
            None,
        ),
    ] {
        let reads = Cell::new(0);
        let reader = |path: &Path| {
            reads.set(reads.get() + 1);
            fs::read_to_string(path)
        };
        let notice = format!(
            "Error: result (120,000 characters) exceeds maximum allowed tokens. Output has been saved to {}.",
            path.display()
        );
        let hook = "post-tool-use";
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(scope, "/", &local, &mut backend);
        let event = ClaudeAdapter::new(hook, scope, &mut checkout)
            .with_spill_reader(&reader)
            .translate_to_hook_event(&delivery(
                hook,
                json!({
                    "hook_event_name": "PostToolUse",
                    "session_id": session_id,
                    "machine_id": hub,
                    "tool_name": "mcp__fixture__show_result",
                    "tool_use_id": "fixture-call",
                    "tool_input": {},
                    "tool_response": notice,
                }),
            ));
        if reads.get() != expected_reads {
            mismatches.push(format!(
                "{id}: expected {expected_reads} reads, got {}",
                reads.get()
            ));
        }
        match (expected_error, event) {
            (None, Ok(Some(event))) => compare(
                mismatches,
                id,
                event.data.get("tool_output").cloned(),
                &json!(expected_output.unwrap_or(&notice)),
            ),
            (Some(expected), Err(error))
                if error.downcast_ref::<io::Error>().map(io::Error::kind) == Some(expected) => {}
            (expected, actual) => {
                mismatches.push(format!(
                    "{id}: expected spill error {expected:?}, got {actual:?}"
                ));
            }
        }
    }
}

#[test]
fn claude_decisions_keep_native_shape() {
    let mut mismatches = Vec::new();
    let mut check = |id: &str, hook: &str, response: Value, expected: Value| {
        let response = response_from_row(&json!({"id": id, "response": response}));
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/", &local, &mut backend);
        match ClaudeAdapter::new(hook, EpochScope::Local, &mut checkout)
            .translate_from_hook_response(response)
        {
            Ok(output) => compare(&mut mismatches, id, Some(Value::Object(output)), &expected),
            Err(error) => mismatches.push(format!("{id}: {error}")),
        }
    };

    for (hook, event_name, carries_context) in [
        ("post-tool-use", "PostToolUse", true),
        ("post-tool-use-failure", "PostToolUseFailure", true),
        ("post-tool-batch", "PostToolBatch", true),
        ("pre-compact", "PreCompact", false),
        ("post-compact", "PostCompact", false),
        ("subagent-start", "SubagentStart", true),
        ("subagent-stop", "SubagentStop", false),
        ("post-model-switch", "PostModelSwitch", true),
    ] {
        let mut expected = json!({"continue": true, "systemMessage": "Observation recorded."});
        if carries_context {
            expected["hookSpecificOutput"] = json!({
                "hookEventName": event_name,
                "additionalContext": "Observation context.",
            });
        }
        check(
            &format!("claude-r44-{hook}-block"),
            hook,
            json!({
                "decision": "block",
                "reason": "Observer cannot stop the session.",
                "context": "Observation context.",
                "system_message": "Observation recorded.",
            }),
            expected,
        );
    }

    for (id, hook, response, expected) in [
        (
            "claude-ctl-session-start-block",
            "session-start",
            json!({"decision": "block", "reason": "Session initialization refused."}),
            json!({"continue": false, "stopReason": "Session initialization refused."}),
        ),
        (
            "claude-ctl-session-end-block",
            "session-end",
            json!({"decision": "block", "reason": "Session end refused."}),
            json!({"continue": false, "stopReason": "Session end refused."}),
        ),
        (
            "claude-ctl-pre-tool-deny-wins",
            "PreToolUse",
            json!({
                "decision": "deny", "reason": "Tool refused.", "permission_decision": "allow",
                "auto_approve": true, "modified_input": {"key": "rewrite"}, "context": "Tool context.",
            }),
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": "deny",
                "permissionDecisionReason": "Tool refused.", "additionalContext": "Tool context.",
            }}),
        ),
        (
            "claude-ctl-permission-block-wins",
            "permission-request",
            json!({
                "decision": "block", "reason": "Permission refused.", "permission_decision": "allow",
                "auto_approve": true, "modified_input": {"key": "rewrite"},
                "updated_permissions": [{"type": "addRules"}],
            }),
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": {"behavior": "deny", "message": "Permission refused.", "interrupt": true},
            }}),
        ),
        (
            "claude-ctl-permission-allow-rewrite",
            "permission-request",
            json!({
                "auto_approve": true, "modified_input": {"key": "rewrite"},
                "updated_permissions": [{"type": "addRules"}],
            }),
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "PermissionRequest", "decision": {
                    "behavior": "allow", "updatedInput": {"key": "rewrite"},
                    "updatedPermissions": [{"type": "addRules"}],
                },
            }}),
        ),
        (
            "claude-ctl-worktree-refusal-wins",
            "worktree-create",
            json!({"decision": "block", "reason": "Worktree refused.", "worktree_path": "/srv/unused"}),
            json!({"continue": true, "decision": "block", "reason": "Worktree refused."}),
        ),
        (
            "claude-ctl-pre-model-switch-block",
            "pre-model-switch",
            json!({
                "decision": "block", "reason": "Model switch refused.",
                "context": "Unrouted context.", "system_message": "Model switch message.",
            }),
            json!({
                "continue": true, "decision": "block", "reason": "Model switch refused.",
                "systemMessage": "Model switch message.",
            }),
        ),
    ] {
        check(id, hook, response, expected);
    }

    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn claude_context_paging_matches_python() {
    use gobby_ingress::adapters::context_limits::additional_context_limit;
    use gobby_ingress::adapters::degradation::{ContextEffect, ContextPiece, page_context};
    use gobby_workflows::event::HookResponse;

    let banner = "Gobby Session ID: demo#24 (fixture-session)";
    let first = "first item ".repeat(35).trim_end().to_owned();
    let second = "second item ".repeat(35).trim_end().to_owned();
    let metadata_text = "CLI-Specific Session ID (external_id): claude-fixture";
    let parts = [
        ("system_message".to_owned(), banner.to_owned()),
        ("rule:first".to_owned(), first.clone()),
        ("rule:second".to_owned(), second.clone()),
        ("metadata".to_owned(), metadata_text.to_owned()),
    ];
    let global = json!(2_000);
    let provider_limit = additional_context_limit(Some("claude"), &json!({"claude": 650}), &global);
    let global_limit = additional_context_limit(Some("claude"), &json!({}), &global);
    let mut initial = HookResponse {
        system_message: Some(banner.into()),
        metadata: json!({
            "_first_hook_for_session": true,
            "session_id": "fixture-session",
            "session_ref": "demo#24",
            "external_id": "claude-fixture",
        })
        .as_object()
        .expect("metadata object")
        .clone(),
        ..HookResponse::default()
    };
    initial.add_context(
        [
            ("rule:first".into(), first),
            ("rule:second".into(), second.clone()),
        ],
        false,
    );

    let mut initial_effects = Vec::new();
    let first_page = page_context(&parts, Some(Vec::new()), 650, |effect| {
        initial_effects.push(effect);
        Ok(())
    })
    .expect("compute the shared pager's first delivery");
    let queued = [
        ("rule:second", second.as_str()),
        ("metadata", metadata_text),
    ]
    .map(|(part, body)| ContextPiece {
        part: part.into(),
        body: body.into(),
        number: 0,
        total: 0,
    })
    .into();
    let continuation = format!("{second}\n\n{metadata_text}");
    let startup_context = parts.map(|(_, body)| body).join("\n\n");
    let mut mismatches = Vec::new();
    for (id, hook, name, response, pending, limit, expected_text, expected_effects) in [
        (
            "claude-context-provider-first-page",
            "SessionStart",
            "SessionStart",
            initial.clone(),
            Vec::new(),
            provider_limit,
            first_page,
            initial_effects,
        ),
        (
            "claude-context-empty-fresh-continuation",
            "post-tool-use",
            "PostToolUse",
            HookResponse::default(),
            queued,
            provider_limit,
            continuation,
            vec![ContextEffect::Stage(Vec::new())],
        ),
        (
            "claude-context-global-startup-banner-once",
            "session-start",
            "SessionStart",
            initial,
            Vec::new(),
            global_limit,
            startup_context,
            Vec::new(),
        ),
    ] {
        let expected = json!({"continue": true, "hookSpecificOutput": {
            "hookEventName": name, "additionalContext": expected_text,
        }});
        let mut effects = Vec::new();
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/", &local, &mut backend);
        let actual = ClaudeAdapter::new(hook, EpochScope::Local, &mut checkout)
            .render_with_context(response, Some(pending), limit, |effect| {
                effects.push(effect);
                Ok(())
            });
        match actual {
            Ok(output) => compare(&mut mismatches, id, Some(Value::Object(output)), &expected),
            Err(error) => mismatches.push(format!("{id}: {error}")),
        }
        if effects != expected_effects {
            mismatches.push(format!(
                "{id}: expected effects {expected_effects:?}, got {effects:?}"
            ));
        }
    }

    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
