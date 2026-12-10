use std::time::{Duration, UNIX_EPOCH};

use gobby_agents::run_reads::{RunSummary, count_run_statuses, select_run_summaries};
use gobby_agents::runs::{AgentRunRow, RunStatus};
use uuid::Uuid;

fn row(id: u128, seconds: u64, status: RunStatus, child: Option<u128>) -> AgentRunRow {
    let created_at = UNIX_EPOCH + Duration::from_secs(seconds);
    AgentRunRow {
        id: Uuid::from_u128(id),
        parent_session_id: Uuid::from_u128(100),
        machine_id: Uuid::from_u128(200),
        provider: "fixture".into(),
        prompt: String::new(),
        status,
        created_at,
        updated_at: created_at,
        child_session_id: child.map(Uuid::from_u128),
        claimed_session_id: None,
        workflow_name: None,
        agent_name: None,
        model: None,
        requested_reasoning_effort: None,
        effective_reasoning_effort: None,
        reasoning_required: false,
        reasoning_status: String::new(),
        reasoning_message: None,
        result: None,
        error: None,
        tool_calls_count: 0,
        turns_used: 0,
        started_at: None,
        completed_at: None,
        sdk_session_id: None,
        continuation_prompt: None,
        task_id: None,
        pid: None,
        terminal_id: None,
        worktree_id: None,
        clone_id: None,
        timeout_seconds: None,
        terminal_reason: None,
        resume_metadata_json: None,
        capture_id: None,
        capture_revision: 0,
        pending_terminal_action: None,
        pending_terminal_reason: None,
        termination_requested_at: None,
        child_status: None,
        wait_kind: None,
        blocked_on_parent: None,
        last_progress_at: None,
    }
}

#[test]
fn summaries_filter_before_descending_limit() {
    let rows = [
        row(1, 10, RunStatus::Running, None),
        row(3, 30, RunStatus::Success, Some(300)),
        row(2, 20, RunStatus::Running, Some(201)),
    ];
    let summaries = select_run_summaries(&rows, Some(RunStatus::Running), 1);
    assert_eq!(
        summaries,
        [RunSummary {
            id: Uuid::from_u128(2),
            parent_session_id: Uuid::from_u128(100),
            child_session_id: Some(Uuid::from_u128(201)),
            status: RunStatus::Running,
            created_at: UNIX_EPOCH + Duration::from_secs(20),
        }]
    );
}

#[test]
fn summaries_preserve_optional_session_metadata_and_empty_list() {
    let rows = [
        row(1, 10, RunStatus::Success, Some(201)),
        row(2, 20, RunStatus::Pending, None),
    ];
    let summaries = select_run_summaries(&rows, None, 10);
    assert_eq!(
        summaries,
        [
            RunSummary {
                id: Uuid::from_u128(2),
                parent_session_id: Uuid::from_u128(100),
                child_session_id: None,
                status: RunStatus::Pending,
                created_at: UNIX_EPOCH + Duration::from_secs(20),
            },
            RunSummary {
                id: Uuid::from_u128(1),
                parent_session_id: Uuid::from_u128(100),
                child_session_id: Some(Uuid::from_u128(201)),
                status: RunStatus::Success,
                created_at: UNIX_EPOCH + Duration::from_secs(10),
            },
        ]
    );
    assert!(select_run_summaries(&[], None, 10).is_empty());
    assert!(select_run_summaries(&rows, None, 0).is_empty());
}

#[test]
fn counts_include_only_observed_statuses() {
    let rows = [
        row(1, 10, RunStatus::Running, None),
        row(2, 20, RunStatus::Success, None),
        row(3, 30, RunStatus::Running, None),
    ];
    let counts = count_run_statuses(&rows);
    assert_eq!(counts.len(), 2);
    assert!(counts.contains(&(RunStatus::Running, 2)));
    assert!(counts.contains(&(RunStatus::Success, 1)));
    assert!(count_run_statuses(&[]).is_empty());
}
