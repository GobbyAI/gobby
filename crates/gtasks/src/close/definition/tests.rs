use serde_json::{Value, json};
use uuid::Uuid;

use super::{ScopedTask, scope_refusal};

const TASK: Uuid = Uuid::from_u128(0x7a0f_3c51_1d2e_4b6a_8c90_5e1f_2a3b_8a11);
const CALLER: Uuid = Uuid::from_u128(0x7a0f_3c51_1d2e_4b6a_8c90_5e1f_2a3b_8f01);
const OTHER: Uuid = Uuid::from_u128(0x7a0f_3c51_1d2e_4b6a_8c90_5e1f_2a3b_8f02);

fn task(category: Option<&str>, owner: Option<Uuid>) -> ScopedTask {
    ScopedTask {
        id: TASK,
        task_type: Some("task".to_owned()),
        category: category.map(str::to_owned),
        owner,
        closed: false,
    }
}

fn scope(fields: Value) -> Value {
    let mut scope = json!({
        "categories": null, "task_types": null, "assigned_only": false, "own_claim_only": false
    });
    scope
        .as_object_mut()
        .expect("scope object")
        .extend(fields.as_object().expect("fields object").clone());
    scope
}

#[test]
fn an_unconstrained_scope_admits_every_task() {
    assert_eq!(
        scope_refusal(&task(None, None), &scope(json!({})), CALLER, None),
        None
    );
}

#[test]
fn declared_constraints_refuse_in_python_order_and_words() {
    let typed = scope(json!({"task_types": ["epic"], "categories": ["docs"]}));
    assert_eq!(
        scope_refusal(&task(Some("code"), None), &typed, CALLER, None).as_deref(),
        Some("The definition's task scope excludes type task.")
    );
    let categorized = scope(json!({"categories": ["docs"], "own_claim_only": true}));
    assert_eq!(
        scope_refusal(&task(None, None), &categorized, CALLER, None).as_deref(),
        Some("The definition's task scope excludes category None.")
    );
    let owned = scope(json!({"own_claim_only": true, "assigned_only": true}));
    assert_eq!(
        scope_refusal(&task(None, Some(OTHER)), &owned, CALLER, Some(TASK)).as_deref(),
        Some("The definition's task scope requires the caller's own claim.")
    );
    let assigned = scope(json!({"assigned_only": true}));
    assert_eq!(
        scope_refusal(&task(None, None), &assigned, CALLER, Some(OTHER)).as_deref(),
        Some("The definition's task scope requires the caller's authenticated run assignment.")
    );
}

#[test]
fn a_matching_claim_and_assignment_are_admitted() {
    let both = scope(json!({
        "task_types": ["task"], "categories": ["code"], "own_claim_only": true,
        "assigned_only": true
    }));
    assert_eq!(
        scope_refusal(&task(Some("code"), Some(CALLER)), &both, CALLER, Some(TASK)),
        None
    );
}
