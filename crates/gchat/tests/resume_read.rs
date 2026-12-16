use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::DateTime;
use gobby_chat::resume_read::{AcpResumeObservation, ChatResumeObservations, ChatResumeReader};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::WebChatRead;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn active_bindings_are_projected_only_for_the_requested_batch() {
    let rows = [
        row(1, "terminal", "example", "one"),
        row(2, "web_chat", "example", "two"),
    ];
    let [one, two] = rows.each_ref().map(|row| row.id);
    let calls = Arc::new(AtomicUsize::new(0));
    let observe = {
        let calls = Arc::clone(&calls);
        move |rows: &[SessionRow]| {
            calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(
                rows.iter().map(|row| row.id).collect::<Vec<_>>(),
                [one, two]
            );
            ChatResumeObservations {
                active_sessions: [one, Uuid::from_u128(3)].into(),
                ..Default::default()
            }
        }
    };
    let result = ChatResumeReader::new(Some(Arc::new(observe)))
        .resume_candidates(&rows)
        .await
        .expect("read resume candidates");

    assert!(result[&one].active);
    assert!(!result[&one].resumable);
    assert!(!result[&two].active);
    assert!(result[&two].resumable);
    assert_eq!(result.len(), 2);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn policy_verdict_applies_only_to_web_chat() {
    let rows = [
        row(1, "web_chat", "example", "one"),
        row(2, "terminal", "example", "two"),
    ];
    let [one, two] = rows.each_ref().map(|row| row.id);
    let observe = move |_: &[SessionRow]| ChatResumeObservations {
        policy_mismatches: [one, two].into(),
        ..Default::default()
    };
    let result = ChatResumeReader::new(Some(Arc::new(observe)))
        .resume_candidates(&rows)
        .await
        .expect("read resume candidates");

    assert!(!result[&one].resumable);
    assert!(!result[&one].active);
    assert!(result[&two].resumable);
}

#[tokio::test]
async fn acp_enrichment_uses_the_live_registry_and_exact_session_key() {
    let rows = [
        row(1, "web_chat", "example", "shared"),
        row(2, "web_chat", "grok", "shared"),
        row(3, "web_chat", "example", ""),
        row(4, "terminal", "example", "shared"),
        row(5, "web_chat", "Example", "shared"),
        row(6, "web_chat", "other", "shared"),
    ];
    let one = rows[0].id;
    let observe = move |_: &[SessionRow]| ChatResumeObservations {
        active_sessions: [one].into(),
        acp_providers: Some(["example".to_owned(), "other".to_owned()].into()),
        acp: [(
            "example".to_owned(),
            AcpResumeObservation {
                capabilities: [("resume".to_owned(), true), ("list".to_owned(), true)].into(),
                additional_directories: [
                    (
                        "shared".to_owned(),
                        json!(["/one", "", null, 42, " ", "/one"]),
                    ),
                    (String::new(), json!(["/unused"])),
                ]
                .into(),
            },
        )]
        .into(),
        ..Default::default()
    };
    let result = ChatResumeReader::new(Some(Arc::new(observe)))
        .resume_candidates(&rows)
        .await
        .expect("read resume candidates");

    assert_eq!(
        json!(result[&one].acp),
        json!({
            "capabilities": {"resume": true, "close": false, "delete": false},
            "additional_directories": ["/one", " ", "/one"],
        })
    );
    assert!(result[&one].active);
    assert!(result[&rows[1].id].acp.is_none());
    assert_eq!(
        json!(result[&rows[2].id].acp)["additional_directories"],
        json!([])
    );
    assert!(result[&rows[3].id].acp.is_none());
    assert!(result[&rows[4].id].acp.is_none());
    assert_eq!(
        json!(result[&rows[5].id].acp)["additional_directories"],
        json!([])
    );
}

#[tokio::test]
async fn unavailable_registry_uses_python_fallback_but_empty_registry_does_not() {
    let rows = [
        row(1, "web_chat", "grok", "one"),
        row(2, "terminal", "grok", "two"),
    ];
    let reader = ChatResumeReader::new(None);
    let result = reader
        .resume_candidates(&rows)
        .await
        .expect("read resume candidates");

    assert_eq!(
        json!(result[&rows[0].id].acp),
        json!({
            "capabilities": {"resume": false, "close": false, "delete": false},
            "additional_directories": [],
        })
    );
    assert!(!result[&rows[0].id].active);
    assert!(result[&rows[0].id].resumable);
    assert!(result[&rows[1].id].acp.is_none());

    let observe = |_: &[SessionRow]| ChatResumeObservations {
        acp_providers: Some(Default::default()),
        ..Default::default()
    };
    let result = ChatResumeReader::new(Some(Arc::new(observe)))
        .resume_candidates(&rows)
        .await
        .expect("read resume candidates");
    assert!(result[&rows[0].id].acp.is_none());
}

fn row(id: u128, session_type: &str, source: &str, external_id: &str) -> SessionRow {
    SessionRow {
        id: Uuid::from_u128(id),
        external_id: external_id.to_owned(),
        machine_id: Uuid::from_u128(10),
        source: source.to_owned(),
        project_id: Uuid::from_u128(20),
        status: None,
        transcript_path: None,
        summary_path: None,
        summary_markdown: None,
        handoff_markdown: None,
        summary_source_context_hash: None,
        summary_generation_mode: None,
        summary_generated_at: None,
        git_branch: None,
        parent_session_id: None,
        transcript_processed: None,
        transcript_processing_failure_count: 0,
        transcript_processing_last_error_code: None,
        transcript_processing_last_error: None,
        transcript_processing_last_failed_at: None,
        reasoning_effort: None,
        agent_depth: None,
        spawned_by_agent_id: None,
        workflow_name: None,
        agent_run_id: None,
        context_injected: None,
        original_prompt: None,
        usage_input_tokens: None,
        usage_output_tokens: None,
        usage_cache_creation_tokens: None,
        usage_cache_read_tokens: None,
        context_window: None,
        context_used_tokens: None,
        context_usage_ratio: None,
        context_usage_source: None,
        context_usage_confidence: None,
        context_usage_updated_at: None,
        last_prompt_input_tokens: None,
        last_prompt_uncached_input_tokens: None,
        last_prompt_cache_read_tokens: None,
        last_prompt_cache_creation_tokens: None,
        last_completion_output_tokens: None,
        terminal_context: None,
        seq_num: None,
        model: None,
        is_local: false,
        had_edits: None,
        chat_mode: None,
        message_count: None,
        turn_count: None,
        tool_call_count: None,
        last_assistant_content: None,
        approved_tools_json: None,
        session_type: session_type.to_owned(),
        sandbox_enabled: None,
        sandbox_policy_hash: None,
        created_at: DateTime::UNIX_EPOCH,
        updated_at: DateTime::UNIX_EPOCH,
        last_activity: DateTime::UNIX_EPOCH,
        workspace_path: None,
        workspace_generation: 0,
        startup_claim_generation: 0,
        startup_claim_owner: None,
        startup_claim_state: String::new(),
        status_line: None,
        project_name: None,
    }
}

#[tokio::test]
async fn runtime_reader_reports_registered_chat_without_an_inflight_turn() {
    let rows = [
        row(1, "web_chat", "example", "one"),
        row(2, "web_chat", "example", "two"),
    ];
    let runtime = Arc::new(ChatRuntime::default());
    runtime.register_conversation(
        "present".into(),
        LiveConversation {
            project_id: rows[0].project_id.to_string(),
            session_id: rows[0].id.to_string(),
            last_activity: DateTime::UNIX_EPOCH,
        },
    );
    runtime.register_conversation(
        "other-project".into(),
        LiveConversation {
            project_id: Uuid::from_u128(21).to_string(),
            session_id: rows[1].id.to_string(),
            last_activity: DateTime::UNIX_EPOCH,
        },
    );
    let reader = ChatResumeReader::with_runtime(
        runtime,
        Arc::new(|| "current".into()),
        Arc::new(|_| ChatResumeObservations::default()),
    );
    let result = reader
        .resume_candidates(&rows)
        .await
        .expect("runtime chat candidates");
    assert!(result[&rows[0].id].active);
    assert!(!result[&rows[0].id].resumable);
    assert!(result[&rows[1].id].resumable);
}

#[tokio::test]
async fn runtime_reader_checks_nonempty_stored_web_chat_policy_hash() {
    let mut rows = [
        row(1, "web_chat", "example", "held"),
        row(2, "web_chat", "example", "same"),
        row(3, "terminal", "example", "terminal"),
        row(4, "web_chat", "example", "absent"),
        row(5, "web_chat", "example", "empty"),
    ];
    rows[0].sandbox_policy_hash = Some("old".into());
    rows[1].sandbox_policy_hash = Some("current".into());
    rows[2].sandbox_policy_hash = Some("old".into());
    rows[4].sandbox_policy_hash = Some(String::new());
    let policy_generation = Arc::new(AtomicUsize::new(0));
    let read_policy = {
        let policy_generation = Arc::clone(&policy_generation);
        move || {
            if policy_generation.load(Ordering::Relaxed) == 0 {
                "current".into()
            } else {
                "old".into()
            }
        }
    };
    let reader = ChatResumeReader::with_runtime(
        Arc::new(ChatRuntime::default()),
        Arc::new(read_policy),
        Arc::new(|_| ChatResumeObservations::default()),
    );
    let result = reader
        .resume_candidates(&rows)
        .await
        .expect("policy candidates");
    assert!(!result[&rows[0].id].resumable);
    assert!(!result[&rows[0].id].active);
    for row in &rows[1..] {
        assert!(result[&row.id].resumable, "{}", row.external_id);
    }
    policy_generation.store(1, Ordering::Relaxed);
    let reloaded = reader
        .resume_candidates(&rows)
        .await
        .expect("reloaded policy candidates");
    assert!(reloaded[&rows[0].id].resumable);
    assert!(!reloaded[&rows[1].id].resumable);
}

#[tokio::test]
async fn runtime_reader_uses_acp_owner_for_the_requested_provider_and_external_id() {
    let rows = [
        row(1, "web_chat", "one-provider", "shared"),
        row(2, "web_chat", "other-provider", "shared"),
        row(3, "web_chat", "one-provider", "uncached"),
    ];
    let held = rows[0].id;
    let observe = move |requested: &[SessionRow]| {
        assert_eq!(requested.len(), 3);
        ChatResumeObservations {
            active_sessions: [held].into(),
            policy_mismatches: [held].into(),
            acp_providers: Some(["one-provider".into(), "other-provider".into()].into()),
            acp: [(
                "one-provider".into(),
                AcpResumeObservation {
                    capabilities: [("resume".into(), true)].into(),
                    additional_directories: [("shared".into(), json!(["/exact"]))].into(),
                },
            )]
            .into(),
        }
    };
    let reader = ChatResumeReader::with_runtime(
        Arc::new(ChatRuntime::default()),
        Arc::new(|| "current".into()),
        Arc::new(observe),
    );
    let result = reader
        .resume_candidates(&rows)
        .await
        .expect("ACP candidates");
    assert_eq!(
        json!(result[&held].acp)["additional_directories"],
        json!(["/exact"])
    );
    assert_eq!(json!(result[&held].acp)["capabilities"]["resume"], true);
    assert!(result[&held].resumable);
    assert_eq!(
        json!(result[&rows[1].id].acp)["capabilities"]["resume"],
        false
    );
    assert_eq!(
        json!(result[&rows[2].id].acp)["additional_directories"],
        json!([])
    );
}
