//! Write routes over a definition that owns a step workflow: create and import write its
//! child row, and restore reads a kept child back. Python keeps the step program out of the
//! parent body and in its own `agent_step_workflows` row
//! (`storage/definitions/agents.py:178-237`), touches the `agent_step_workflows` revision when
//! it writes that row (`:714-717`), and reads it back into the answer's `definition_json` and
//! `step_workflow_id` (`:257-268,285-300`).
//!
//! The step program is the recorded sync case `sync_agents_first_with_step_workflow`
//! (`tests/contracts/catalog/catalog_tpl/sync.json`); its stored child is that case's row.

use axum::http::Method;
use serde_json::{Value, json};

use super::{
    CREATED_JSON, DEFINITIONS, QUIET, RESTORABLE, Writes, definition, imported_body, seeded_body,
    stored_body,
};
use crate::common;

/// The recorded step program, as a create request carries it.
pub(super) const STEP_REQUEST: &str = r#"{"steps": [{"name": "begin", "transitions": [{"to": "finish", "when": "variables.get('ready')"}]}, {"name": "finish"}], "exit_condition": "current_step == 'finish'"}"#;

/// The recorded child's `steps_json` in the database's key order: the stored text, and the
/// steps Python's `json.dumps` writes into the answer.
pub(super) const STEPS_TEXT: &str = r#"[{"idle": false, "name": "begin", "on_exit": [], "on_enter": [], "exit_when": null, "description": null, "transitions": [{"to": "finish", "when": "variables.get('ready')", "on_transition": []}], "on_mcp_error": [], "allowed_tools": "all", "blocked_tools": [], "on_mcp_before": [], "on_mcp_success": [], "status_message": null, "mcp_error_policy": null, "allowed_mcp_tools": "all", "blocked_mcp_tools": []}, {"idle": false, "name": "finish", "on_exit": [], "on_enter": [], "exit_when": null, "description": null, "transitions": [], "on_mcp_error": [], "allowed_tools": "all", "blocked_tools": [], "on_mcp_before": [], "on_mcp_success": [], "status_message": null, "mcp_error_policy": null, "allowed_mcp_tools": "all", "blocked_mcp_tools": []}]"#;

pub(super) const EXIT: &str = "current_step == 'finish'";

/// A child row seeded beside the restorable seed.
pub(super) const SEEDED_CHILD: &str = "73000000-0000-4000-8000-000000000001";

/// The answer's body text: the stored parent text with the read-back child appended last
/// (`agents.py:263-268`).
fn with_steps(parent: &str) -> String {
    let open = parent.strip_suffix('}').expect("an object's text");
    format!(
        "{open}, \"step_workflow\": {{\"variables\": {{}}, \"exit_condition\": \"{EXIT}\", \
         \"steps\": {STEPS_TEXT}}}}}"
    )
}

/// A stored `agent_step_workflows` row.
#[derive(Debug, PartialEq)]
pub(super) struct Child {
    pub(super) id: String,
    pub(super) steps: String,
    pub(super) variables: String,
    pub(super) exit_condition: Option<String>,
}

impl Writes {
    /// The `agent_step_workflows` definition revision; zero before the first write.
    pub(super) async fn steps_revision(&self) -> i64 {
        self.client
            .query_one(
                "SELECT COALESCE((SELECT revision::bigint FROM definition_revisions
                                  WHERE domain = 'agent_step_workflows'), 0)",
                &[],
            )
            .await
            .expect("read the step-workflow revision")
            .get(0)
    }

    /// The child rows of definition `id`.
    pub(super) async fn children(&self, id: &str) -> Vec<Child> {
        self.client
            .query(
                "SELECT id::text, steps_json::text, variables_json::text, exit_condition
                   FROM agent_step_workflows WHERE agent_definition_id = $1::text::uuid",
                &[&id],
            )
            .await
            .expect("read the child rows")
            .iter()
            .map(|row| Child {
                id: row.get(0),
                steps: row.get(1),
                variables: row.get(2),
                exit_condition: row.get(3),
            })
            .collect()
    }

    /// Seeds the recorded child under definition `parent`.
    pub(super) async fn seed_child(&self, id: &str, parent: &str) {
        self.client
            .execute(
                "INSERT INTO agent_step_workflows
                     (id, agent_definition_id, steps_json, variables_json, exit_condition)
                 VALUES ($1::text::uuid, $2::text::uuid, $3::text::jsonb, '{}', $4)",
                &[&id, &parent, &STEPS_TEXT, &EXIT],
            )
            .await
            .expect("seed a child row");
    }
}

/// The answer's `step_workflow_id` names the one stored child, which holds the recorded
/// program.
async fn assert_one_child(writes: &Writes, written: &serde_json::Map<String, Value>) {
    let id = written["id"].as_str().expect("an id");
    let children = writes.children(id).await;
    assert_eq!(children.len(), 1, "one child row for {id}");
    let child = &children[0];
    assert_eq!(
        written["step_workflow_id"],
        json!(child.id),
        "the answer names the stored child"
    );
    assert_eq!(child.steps, STEPS_TEXT, "the recorded steps_json");
    assert_eq!(child.variables, "{}");
    assert_eq!(child.exit_condition.as_deref(), Some(EXIT));
}

#[tokio::test]
async fn agent_definition_create_writes_the_step_workflow_child() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let (agents, steps) = (writes.revision().await, writes.steps_revision().await);

    let request = format!(
        r#"{{"name": "synthetic-tpl-ag-stepped", "description": "Synthetic.", "prompts": {{"agent": "Synthetic agent prompt."}}, "step_workflow": {STEP_REQUEST}}}"#
    );
    let answer = writes
        .send(&Method::POST, DEFINITIONS, Some(&request))
        .await;
    let (status, body) = answer.json();
    assert_eq!(status, 200, "create with a step workflow: {body}");
    let created = definition(&body);
    let parent = CREATED_JSON.replace("synthetic-tpl-ag-created", "synthetic-tpl-ag-stepped");
    let id = created["id"].as_str().expect("an id");
    assert_eq!(
        writes.row(id).await.body,
        parent,
        "the parent body keeps the step program out"
    );
    assert_eq!(
        created["definition_json"],
        json!(with_steps(&parent)),
        "the answer reads the child back"
    );
    assert_one_child(&writes, created).await;
    assert_eq!(writes.revision().await, agents + 1, "agents advances once");
    assert_eq!(
        writes.steps_revision().await,
        steps + 1,
        "agent_step_workflows advances once"
    );
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_import_writes_the_template_step_workflow() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let (agents, steps) = (writes.revision().await, writes.steps_revision().await);

    let uri = format!("{DEFINITIONS}/import/synthetic-stepped");
    let answer = writes.send(&Method::POST, &uri, None).await;
    let (status, body) = answer.json();
    assert_eq!(status, 200, "{uri}: {body}");
    let imported = definition(&body);
    assert_eq!(imported["name"], "synthetic-stepped");
    let stored = writes
        .row(imported["id"].as_str().expect("an id"))
        .await
        .body;
    assert_eq!(
        serde_json::from_str::<Value>(&stored).expect("JSON body text"),
        imported_body("synthetic-stepped", "stepped", Value::Null),
        "the parent body keeps the step program out"
    );
    assert_eq!(
        imported["definition_json"],
        json!(with_steps(&stored)),
        "the answer reads the child back"
    );
    assert_one_child(&writes, imported).await;
    assert_eq!(writes.revision().await, agents + 1);
    assert_eq!(writes.steps_revision().await, steps + 1);
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}

#[tokio::test]
async fn agent_definition_restore_reads_back_the_kept_step_workflow() {
    let Some(writes) = Writes::open().await else {
        return;
    };
    let name = "synthetic-tpl-ag-restore";
    writes
        .seed(
            RESTORABLE,
            name,
            &seeded_body(name),
            r#"["synthetic"]"#,
            true,
        )
        .await;
    writes.seed_child(SEEDED_CHILD, RESTORABLE).await;
    let (agents, steps) = (writes.revision().await, writes.steps_revision().await);

    let answer = writes
        .send(
            &Method::POST,
            &format!("{DEFINITIONS}/{RESTORABLE}/restore"),
            None,
        )
        .await;
    let (status, body) = answer.json();
    assert_eq!(status, 200, "restore with a child: {body}");
    let restored = definition(&body);
    assert_eq!(restored["step_workflow_id"], SEEDED_CHILD);
    assert_eq!(
        restored["definition_json"],
        json!(with_steps(&stored_body(name))),
        "the answer reads the kept child back"
    );
    assert_one_child(&writes, restored).await;
    assert_eq!(writes.revision().await, agents + 1);
    assert_eq!(
        writes.steps_revision().await,
        steps,
        "a restore leaves the child and its revision alone (agents.py:535-540)"
    );
    common::assert_never_dialed(&writes.dialed, QUIET).await;
}
