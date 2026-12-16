use gobby_core::postgres_pool::Pool;
use gobby_projects::projects::model_policy::{ProjectModelPolicyError, read_model_policy};
use serde_json::{Value, json};
use uuid::Uuid;

use super::attachment_upload::{PROJECT, database};

const OTHER: &str = "ddb2a8f3-a36c-4cfe-8d42-dd97427bf312";

fn writer(policy: Value) -> Value {
    json!({"event": "session_start", "effects": [
        {"type": "set_variable", "variable": "project_policy", "value": policy}
    ]})
}

async fn rule(
    pool: &Pool,
    project: Option<&str>,
    name: &str,
    source: &str,
    enabled: bool,
    body: Value,
) {
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO rule_definitions (id, project_id, name, source, enabled, definition_json)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, $4, $5::text::jsonb)",
            &[&project, &name, &source, &enabled, &body.to_string()],
        )
        .await
        .unwrap();
}

fn fixture_project() -> Option<Uuid> {
    Some(PROJECT.parse().unwrap())
}

#[tokio::test]
async fn no_policy_writers_yield_empty_defaults() {
    let (_database, pool) = database().await.expect("isolated hub required");
    let policy = read_model_policy(&pool, fixture_project()).await.unwrap();
    assert!(policy.defaults.is_empty());
    assert!(policy.denylist.is_empty());
}

#[tokio::test]
async fn installed_project_override_preserves_typed_choices() {
    let (_database, pool) = database().await.expect("isolated hub required");
    rule(
        &pool,
        None,
        "fixture-model-policy",
        "installed",
        true,
        writer(json!({"default_model_denylist": ["global-only"]})),
    )
    .await;
    rule(&pool, Some(PROJECT), "fixture-model-policy", "installed", true,
        writer(json!({
            "agent_model_defaults": {"fixture-agent": {
                "provider": "fixture-provider", "model": "fixture-primary",
                "reasoning_effort": "high", "fallbacks": [
                    {"provider": "fixture-peer", "model": "fixture-second"},
                    {"provider": "fixture-provider", "model": "fixture-third", "reasoning_effort": "low"}
                ]
            }},
            "default_model_denylist": ["  MiXeD  ", " ", "Another"],
            "unrelated_policy": true
        }))).await;
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'Other fixture project')",
            &[&OTHER],
        )
        .await
        .unwrap();
    rule(
        &pool,
        Some(OTHER),
        "fixture-foreign",
        "custom",
        false,
        writer(json!({})),
    )
    .await;

    let policy = read_model_policy(&pool, fixture_project()).await.unwrap();
    let entry = &policy.defaults["fixture-agent"];
    assert_eq!(entry.primary.provider, "fixture-provider");
    assert_eq!(entry.primary.model, "fixture-primary");
    assert_eq!(entry.primary.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(entry.fallbacks.len(), 2);
    assert_eq!(entry.fallbacks[0].provider, "fixture-peer");
    assert_eq!(entry.fallbacks[0].model, "fixture-second");
    assert!(entry.fallbacks[0].reasoning_effort.is_none());
    assert_eq!(entry.fallbacks[1].model, "fixture-third");
    assert_eq!(entry.fallbacks[1].reasoning_effort.as_deref(), Some("low"));
    assert_eq!(policy.denylist, ["mixed", "another"]);
}

#[tokio::test]
async fn disabled_installed_project_row_displaces_enabled_global_row() {
    let (_database, pool) = database().await.expect("isolated hub required");
    rule(
        &pool,
        None,
        "fixture-model-policy",
        "installed",
        true,
        writer(json!({"default_model_denylist": ["global-only"]})),
    )
    .await;
    rule(
        &pool,
        Some(PROJECT),
        "fixture-model-policy",
        "installed",
        false,
        writer(json!({"default_model_denylist": ["disabled"]})),
    )
    .await;
    assert_eq!(
        read_model_policy(&pool, None).await.unwrap().denylist,
        ["global-only"]
    );
    assert!(
        read_model_policy(&pool, fixture_project())
            .await
            .unwrap()
            .denylist
            .is_empty()
    );
}

#[tokio::test]
async fn disabled_custom_shadow_rejects_installed_policy() {
    let (_database, pool) = database().await.expect("isolated hub required");
    rule(
        &pool,
        None,
        "fixture-model-policy",
        "installed",
        true,
        writer(json!({})),
    )
    .await;
    rule(
        &pool,
        Some(PROJECT),
        "fixture-model-policy",
        "custom",
        false,
        json!({"event": "session_start", "effects": []}),
    )
    .await;
    assert!(matches!(
        read_model_policy(&pool, fixture_project()).await,
        Err(ProjectModelPolicyError::InvalidPolicy)
    ));
}

#[tokio::test]
async fn conflicting_installed_writers_reject_policy() {
    let (_database, pool) = database().await.expect("isolated hub required");
    rule(
        &pool,
        None,
        "fixture-first-policy",
        "installed",
        true,
        writer(json!({})),
    )
    .await;
    rule(
        &pool,
        None,
        "fixture-second-policy",
        "installed",
        true,
        writer(json!({"default_model_denylist": ["different"]})),
    )
    .await;
    assert!(matches!(
        read_model_policy(&pool, fixture_project()).await,
        Err(ProjectModelPolicyError::InvalidPolicy)
    ));
}

#[tokio::test]
async fn python_equivalent_installed_writers_agree() {
    let (_database, pool) = database().await.expect("isolated hub required");
    rule(
        &pool,
        None,
        "fixture-first-policy",
        "installed",
        true,
        writer(json!({"default_model_denylist": ["Fixture"], "unrelated_policy": [1, true]})),
    )
    .await;
    rule(
        &pool,
        None,
        "fixture-second-policy",
        "installed",
        true,
        writer(json!({"default_model_denylist": ["Fixture"], "unrelated_policy": [1.0, 1]})),
    )
    .await;
    let policy = read_model_policy(&pool, fixture_project()).await.unwrap();
    assert_eq!(policy.denylist, ["fixture"]);
}

#[tokio::test]
async fn malformed_installed_value_rejects_policy() {
    let (_database, pool) = database().await.expect("isolated hub required");
    rule(
        &pool,
        None,
        "fixture-model-policy",
        "installed",
        true,
        writer(json!([])),
    )
    .await;
    assert!(matches!(
        read_model_policy(&pool, fixture_project()).await,
        Err(ProjectModelPolicyError::InvalidPolicy)
    ));
}

#[tokio::test]
async fn malformed_fallback_rejects_model_defaults() {
    let (_database, pool) = database().await.expect("isolated hub required");
    rule(
        &pool,
        None,
        "fixture-model-policy",
        "installed",
        true,
        writer(json!({"agent_model_defaults": {"fixture-agent": {
            "provider": "fixture-provider", "model": "fixture-primary",
            "fallbacks": [{"provider": "fixture-peer", "model": " "}]
        }}})),
    )
    .await;
    let error = read_model_policy(&pool, fixture_project())
        .await
        .expect_err("a blank fallback model must refuse the policy");
    assert_eq!(
        error.to_string(),
        "agent_model_defaults.fixture-agent.fallbacks[0] needs a provider and a model"
    );
}
