//! The audit row a step check leaves (`src/gobby/workflows/engine/enforcement_audit.py:40-58`,
//! `src/gobby/storage/workflow_audit.py:55-146`).

#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
mod support;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_workflows::engine::lifecycle::{DenialRecord, EnforcementDenial};
use gobby_workflows::engine::step_audit::{StepAuditRow, audit_row, write};
use gobby_workflows::engine::step_tools::{ActiveStep, StepOutcome, StepRules};
use serde_json::{Map, Value, json};
use step_state_fixtures::seed_step_fixture;
use support::{fixture_pool, fixture_runtime, migrated_database};
use uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(42);
const CALL_TOOL: &str = "mcp__gobby__call_tool";

fn step() -> ActiveStep {
    ActiveStep {
        agent_name: "quartz".to_owned(),
        rules: StepRules {
            name: "polish".to_owned(),
            ..StepRules::default()
        },
        variables: Map::new(),
    }
}

fn denied(reason: &str, mcp_key: Option<&str>) -> StepOutcome {
    StepOutcome::Deny(EnforcementDenial {
        rule_name: "step-tool-enforcement",
        reason: reason.to_owned(),
        record: DenialRecord {
            rule: "sample-block",
            target: "sample:target".to_owned(),
            mcp_key: mcp_key.map(str::to_owned),
        },
    })
}

fn row(tool_name: &str, result: &'static str, reason: &str, context: Value) -> StepAuditRow {
    StepAuditRow {
        step: "polish".to_owned(),
        tool_name: tool_name.to_owned(),
        result,
        reason: reason.to_owned(),
        context,
    }
}

/// A refusal is recorded under its MCP key as the call spells it, or else under the raw tool name,
/// with its whole reason. The only admission recorded is the claim of the run's own task
/// (enforcement_checks.py:785-793).
#[test]
fn refusals_and_the_own_claim_leave_a_row() {
    let long = "Refused. ".repeat(600);
    let plain = json!({"workflow": "quartz", "step": "polish"});
    let keyed = |key: &str| json!({"workflow": "quartz", "step": "polish", "mcp_key": key});
    let admit = |clears: Option<&str>| StepOutcome::Admit {
        clears: clears.map(str::to_owned),
    };
    let rows = [
        (
            "Edit",
            denied(&long, None),
            Some(row("Edit", "block", &long, plain.clone())),
        ),
        (
            "mcp_gobby_set_variable",
            denied("Refused.", None),
            Some(row("mcp_gobby_set_variable", "block", "Refused.", plain)),
        ),
        (
            CALL_TOOL,
            denied("Refused.", Some("Notes:Erase")),
            Some(row(
                "Notes:Erase",
                "block",
                "Refused.",
                keyed("Notes:Erase"),
            )),
        ),
        (
            CALL_TOOL,
            StepOutcome::OwnClaim {
                clears: "mcp:gobby-tasks:claim_task".to_owned(),
            },
            Some(row(
                "gobby-tasks:claim_task",
                "allow",
                "claim_task targets this run's own task",
                keyed("gobby-tasks:claim_task"),
            )),
        ),
        // A claim the step's allowlist admits is an ordinary admission.
        (CALL_TOOL, admit(Some("mcp:gobby-tasks:claim_task")), None),
        (CALL_TOOL, admit(None), None),
        (
            CALL_TOOL,
            StepOutcome::EarlyExit(Some("polish".to_owned())),
            None,
        ),
        (CALL_TOOL, StepOutcome::EarlyExit(None), None),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (tool_name, outcome, answer) in rows {
        let case = format!("{tool_name}: {outcome:?}");
        actual.push((case.clone(), audit_row(&step(), tool_name, &outcome)));
        expected.push((case, answer));
    }
    assert_eq!(actual, expected);
}

/// Every stored column but the id and the time, in insertion order.
async fn stored(pool: &Pool) -> Vec<Value> {
    let client = pool.get().await.expect("fixture audit reader");
    client
        .query(
            "SELECT (to_jsonb(a) - 'id' - 'timestamp')::text FROM workflow_audit_log a ORDER BY id",
            &[],
        )
        .await
        .expect("read fixture audit rows")
        .iter()
        .map(|row| serde_json::from_str(&row.get::<_, String>(0)).expect("decode fixture row"))
        .collect()
}

fn sample() -> StepAuditRow {
    row(
        "Notes:Erase",
        "block",
        "Refused.",
        json!({"workflow": "quartz", "step": "polish", "mcp_key": "Notes:Erase"}),
    )
}

fn sample_columns() -> Value {
    json!({
        "session_id": SESSION.to_string(),
        "step": "polish",
        "event_type": "tool_call",
        "tool_name": "Notes:Erase",
        "rule_id": null,
        "condition": null,
        "result": "block",
        "reason": "Refused.",
        "context": {"workflow": "quartz", "step": "polish", "mcp_key": "Notes:Erase"},
    })
}

/// workflow_audit.py:83-114: the row joins the caller's transaction. A session without a row is
/// dropped without an error, and the transaction goes on.
#[test]
fn audit_row_is_stored_unless_its_session_is_gone() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    fixture_runtime().block_on(async {
        let written: Result<(), TransactionError> = pool
            .transaction(None, async |txn| {
                write(txn, Uuid::from_u128(404), &sample()).await?;
                write(txn, SESSION, &sample()).await
            })
            .await;
        written.expect("both writes answer without an error");
        assert_eq!(stored(&pool).await, vec![sample_columns()]);
    });
}

/// Any other database error reaches the caller, and nothing of its transaction is kept. PostgreSQL
/// text holds no NUL.
#[test]
fn failed_audit_write_reaches_the_caller() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    fixture_runtime().block_on(async {
        let refused = StepAuditRow {
            reason: "Refused\0.".to_owned(),
            ..sample()
        };
        let written: Result<(), TransactionError> = pool
            .transaction(None, async |txn| {
                write(txn, SESSION, &sample()).await?;
                write(txn, SESSION, &refused).await
            })
            .await;
        assert!(
            matches!(written, Err(TransactionError::Server(_))),
            "{written:?}"
        );
        assert_eq!(stored(&pool).await, Vec::<Value>::new());
    });
}
