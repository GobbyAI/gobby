use std::sync::Mutex;

use gobby_workflows::event::HookDecision;
use serde_json::json;

use super::*;

const PROJECT: Uuid = Uuid::from_u128(0x52);

#[derive(Default)]
struct Fixture {
    requests: Mutex<Vec<Option<Uuid>>>,
    fail_list: bool,
    fail_render: bool,
}

impl SkillHintSource for Fixture {
    fn installed_skills(
        &self,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<InstalledSkillTriggers>, HandlerError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(project);
            if self.fail_list {
                return Err(HandlerError::Handler {
                    message: "list fixture".into(),
                });
            }
            Ok(vec![
                InstalledSkillTriggers {
                    name: "synthetic-partial".into(),
                    triggers: vec!["river otter bridge delta fog".into()],
                    metadata: None,
                },
                InstalledSkillTriggers {
                    name: "synthetic-exact".into(),
                    triggers: vec!["RIVER otter otter bridge".into()],
                    metadata: Some(json!({"gobby": {"triggers": "delta, bridge"}})),
                },
                InstalledSkillTriggers {
                    name: "synthetic-tie".into(),
                    triggers: vec![],
                    metadata: Some(json!({"gobby": {"triggers": ["otter bridge delta"]}})),
                },
            ])
        })
    }

    fn render_hint<'a>(
        &'a self,
        project: Option<Uuid>,
        skill_name: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(async move {
            assert_eq!(project, Some(PROJECT));
            if self.fail_render {
                return Err(HandlerError::Handler {
                    message: "render fixture".into(),
                });
            }
            Ok(format!("fixture hint for {skill_name}"))
        })
    }
}

#[tokio::test]
async fn appends_only_the_highest_scored_hint_and_preserves_catalog_order_for_ties() {
    let fixture = Fixture::default();
    let mut response = HookResponse {
        context: Some("existing".into()),
        ..HookResponse::default()
    };
    add_skill_prompt_hint(
        &fixture,
        Some(PROJECT),
        "RIVER, otter bridge: delta!",
        false,
        &mut response,
    )
    .await;
    assert_eq!(*fixture.requests.lock().unwrap(), vec![Some(PROJECT)]);
    assert_eq!(
        response.context.as_deref(),
        Some("existing\n\nfixture hint for synthetic-exact")
    );
    assert_eq!(
        response.context_parts.last(),
        Some(&(
            "skill_suggestions".into(),
            "fixture hint for synthetic-exact".into()
        ))
    );
    assert_eq!(response.decision, HookDecision::Allow);
}

#[tokio::test]
async fn command_and_intercepted_prompts_never_read_the_catalog() {
    let fixture = Fixture::default();
    let mut response = HookResponse::default();
    for (prompt, intercepted) in [
        (" /river otter bridge delta", false),
        ("$river otter bridge delta", false),
        ("river otter bridge delta", true),
        ("  ", false),
    ] {
        add_skill_prompt_hint(&fixture, None, prompt, intercepted, &mut response).await;
    }
    assert!(fixture.requests.lock().unwrap().is_empty());
    assert!(response.context.is_none());
}

#[tokio::test]
async fn low_scores_and_catalog_failures_preserve_allow() {
    for (fixture, prompt) in [
        (Fixture::default(), "river"),
        (
            Fixture {
                fail_list: true,
                ..Fixture::default()
            },
            "river otter bridge delta",
        ),
    ] {
        let mut response = HookResponse::default();
        add_skill_prompt_hint(&fixture, None, prompt, false, &mut response).await;
        assert_eq!(*fixture.requests.lock().unwrap(), vec![None]);
        assert!(response.context.is_none());
        assert_eq!(response.decision, HookDecision::Allow);
    }
}

#[tokio::test]
async fn render_failure_uses_the_skill_fetch_fallback() {
    let fixture = Fixture {
        fail_render: true,
        ..Fixture::default()
    };
    let mut response = HookResponse::default();
    add_skill_prompt_hint(
        &fixture,
        Some(PROJECT),
        "river otter bridge delta",
        false,
        &mut response,
    )
    .await;
    let hint = response
        .context
        .as_deref()
        .expect("expected a fallback skill hint");
    assert_eq!(
        hint,
        "Relevant skill available. Load and fully read the skill in its own outer tool result: \
         call_tool(\"gobby-skills\", \"get_skill\", {\"name\":\"synthetic-exact\"}). Then continue."
    );
    assert_eq!(response.decision, HookDecision::Allow);
}

#[test]
fn includes_scores_at_the_threshold() {
    let skills = [InstalledSkillTriggers {
        name: "synthetic-threshold".into(),
        triggers: vec!["one two three four five six seven eight nine ten".into()],
        metadata: None,
    }];
    assert_eq!(
        best_match(&skills, "one two three four five six seven"),
        Some("synthetic-threshold")
    );
    assert_eq!(best_match(&skills, "one two three four five six"), None);
}
