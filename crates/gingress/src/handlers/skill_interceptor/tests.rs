use std::sync::Mutex;

use gobby_workflows::event::HookDecision;
use serde_json::json;

use super::*;

const PROJECT: Uuid = Uuid::from_u128(1);
const SESSION: Uuid = Uuid::from_u128(2);
const ROUTER: &str = "Gobby router resolved through its capability catalog";
const CATALOG: &str = r#"{
    "version": 1,
    "capabilities": [{
        "name": "synthetic-index",
        "description": "Index description",
        "when": "When inspecting an index",
        "overview": "references/synthetic/overview.md",
        "topics": [{
            "name": "layout",
            "description": "Layout description",
            "when": "When inspecting a layout",
            "path": "references/synthetic/layout.md"
        }]
    }]
}"#;

#[tokio::test]
async fn folded_skill_catalog_rejects_duplicate_keys() {
    let catalog = CATALOG
        .strip_suffix('}')
        .expect("fixture ends with a JSON object");
    let entry = r#""synthetic-legacy": "gobby:references/synthetic/layout.md""#;
    let single_entry = format!(r#"{catalog}, "folded_skills": {{{entry}}}}}"#);
    assert!(
        call("gobby", "", Some(&single_entry), None)
            .await
            .unwrap()
            .is_some()
    );

    let duplicate_entries = format!(r#"{catalog}, "folded_skills": {{{entry},{entry}}}}}"#);
    assert_eq!(
        call("gobby", "", Some(&duplicate_entries), None)
            .await
            .unwrap_err(),
        SkillInterceptionError::Unavailable
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Read {
    Installed(Option<Uuid>, bool),
    Exclusions(Uuid, Option<Uuid>),
}

#[derive(Default)]
struct Fixture {
    reads: Mutex<Vec<Read>>,
    unavailable: bool,
    exclusions_fail: bool,
}

fn handler_fault() -> HandlerError {
    HandlerError::Handler {
        message: "fixture exclusion failure".into(),
    }
}

impl SkillMetadataSource for Fixture {
    fn installed(
        &self,
        project: Option<Uuid>,
        require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        Box::pin(async move {
            self.reads
                .lock()
                .unwrap()
                .push(Read::Installed(project, require_complete));
            if self.unavailable {
                return Err(SkillInterceptionError::Unavailable);
            }
            Ok([
                ("synthetic-index", "Standalone index", json!({})),
                (
                    "synthetic-visible",
                    "Visible skill",
                    json!({"gobby":{"levels":["deep"]}}),
                ),
                ("gobby-synthetic-short", "", json!({})),
                ("synthetic-hidden", "Hidden skill", json!({})),
                (
                    "synthetic-internal",
                    "Internal skill",
                    json!({"gobby":{"internal":true}}),
                ),
                (
                    "synthetic-always",
                    "Always applies",
                    json!({"skillport":{"alwaysApply":true}}),
                ),
            ]
            .map(|(name, description, metadata)| InstalledSkill {
                name: name.into(),
                description: description.into(),
                internal: false,
                metadata: Some(metadata),
            })
            .into())
        })
    }

    fn exclusions(
        &self,
        session: Uuid,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        Box::pin(async move {
            self.reads
                .lock()
                .unwrap()
                .push(Read::Exclusions(session, project));
            if self.exclusions_fail {
                return Err(handler_fault());
            }
            Ok(vec!["synthetic-hidden".into()])
        })
    }
}

async fn call(
    name: &str,
    args: &str,
    catalog: Option<&str>,
    source: Option<&Fixture>,
) -> Result<Option<HookResponse>, SkillInterceptionError> {
    let input = Map::from_iter([
        ("skill".into(), json!(name)),
        ("args".into(), json!(args)),
        ("project_id".into(), json!(Uuid::nil())),
        ("session_id".into(), json!(Uuid::nil())),
    ]);
    resolve_skill(
        &input,
        Some(&PROJECT.to_string()),
        Some(SESSION),
        catalog,
        source.map(|source| source as &dyn SkillMetadataSource),
    )
    .await
}

fn blocked(result: Result<Option<HookResponse>, SkillInterceptionError>, reason: &str) -> String {
    let response = result
        .expect("skill interception succeeded")
        .expect("skill request intercepted");
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(response.reason.as_deref(), Some(reason));
    assert!(response.modified_input.is_none());
    response.context.expect("visible instruction context")
}

#[tokio::test]
async fn empty_and_foreign_names_fall_back_without_source_reads() {
    let source = Fixture {
        unavailable: true,
        ..Fixture::default()
    };
    for name in [
        "",
        "provider:synthetic-visible",
        "gobby:provider:synthetic-visible",
    ] {
        assert!(
            call(name, "", Some("invalid"), Some(&source))
                .await
                .unwrap()
                .is_none()
        );
    }
    assert!(source.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bare_unknown_and_ambiguous_names_fall_back_after_metadata_lookup() {
    let source = Fixture::default();
    for name in ["synthetic-missing", "synthetic-"] {
        assert!(
            call(name, "", Some("invalid"), Some(&source))
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        *source.reads.lock().unwrap(),
        [
            Read::Installed(Some(PROJECT), false),
            Read::Installed(Some(PROJECT), false)
        ]
    );
}

#[tokio::test]
async fn installed_names_resolve_exact_prefixed_and_unique_matches() {
    let source = Fixture::default();
    for (request, accepted, catalog) in [
        ("SYNTHETIC-VISIBLE", "synthetic-visible", None),
        ("synthetic-short", "gobby-synthetic-short", None),
        ("synthetic-vis", "synthetic-visible", None),
        (
            "gobby:synthetic-visible",
            "synthetic-visible",
            Some(CATALOG),
        ),
    ] {
        let context = blocked(
            call(request, "deep argument", catalog, Some(&source)).await,
            &format!("Gobby skill '{accepted}' resolved locally — fetch it with gobby-skills"),
        );
        let name_separator = if accepted == "synthetic-visible" {
            ": "
        } else {
            ":"
        };
        assert!(context.contains(&format!("\"name\"{name_separator}\"{accepted}\"")));
        assert_eq!(
            context.contains("\"level\": \"deep\""),
            accepted == "synthetic-visible"
        );
        assert!(context.ends_with("\n\nUser arguments: deep argument"));
    }
}

#[tokio::test]
async fn bare_name_matching_a_capability_resolves_the_installed_skill() {
    let source = Fixture::default();
    let context = blocked(
        call("synthetic-index", "", Some(CATALOG), Some(&source)).await,
        "Gobby skill 'synthetic-index' resolved locally — fetch it with gobby-skills",
    );
    assert!(context.contains("synthetic-index"));
    assert!(!context.contains("references/synthetic/overview.md"));
}

#[tokio::test]
async fn qualified_capability_loads_overview_conditions_and_arguments() {
    let source = Fixture {
        unavailable: true,
        ..Fixture::default()
    };
    let context = blocked(
        call(
            "gobby:synthetic-index",
            "inspect a layout",
            Some(CATALOG),
            Some(&source),
        )
        .await,
        ROUTER,
    );
    assert!(context.contains("gobby:references/synthetic/overview.md"));
    assert!(context.contains("references/synthetic/layout.md: When inspecting a layout"));
    assert!(context.ends_with("\n\nUser arguments: inspect a layout"));
    assert!(source.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn router_reference_requests_distinguish_list_exact_topic_and_unknown_topic() {
    for (args, expected) in [
        (
            "synthetic-index references",
            "/gobby synthetic-index references layout",
        ),
        (
            "synthetic-index references layout",
            "gobby:references/synthetic/layout.md",
        ),
        (
            "synthetic-index references other",
            "Unknown synthetic-index reference 'other'.",
        ),
    ] {
        let context = blocked(call("gobby", args, Some(CATALOG), None).await, ROUTER);
        assert!(context.contains(expected), "{context}");
        assert!(!context.contains("User arguments:"));
    }
}

#[tokio::test]
async fn router_explicit_skill_overrides_a_capability_collision() {
    let source = Fixture::default();
    let context = blocked(
        call(
            "gobby",
            "skill synthetic-index raw words",
            Some(CATALOG),
            Some(&source),
        )
        .await,
        ROUTER,
    );
    assert!(context.contains("synthetic-index"));
    assert!(!context.contains("references/synthetic/overview.md"));
    assert!(context.ends_with("\n\nUser arguments: raw words"));
}

#[tokio::test]
async fn router_help_and_unknown_requests_include_only_visible_menu_entries() {
    for (args, unknown) in [("", false), ("skill", false), ("synthetic-missing", true)] {
        let source = Fixture::default();
        let context = blocked(
            call("gobby", args, Some(CATALOG), Some(&source)).await,
            ROUTER,
        );
        assert_eq!(
            context.starts_with("Unknown Gobby name 'synthetic-missing'."),
            unknown
        );
        assert!(context.contains("Installed standalone skills:"));
        assert!(context.contains("/gobby skill synthetic-index"));
        assert!(context.contains("/gobby synthetic-visible"));
        for omitted in ["synthetic-hidden", "synthetic-internal", "synthetic-always"] {
            assert!(!context.contains(omitted));
        }
        assert!(context.ends_with("Menus list choices only; do not execute listed operations."));
        assert!(
            source
                .reads
                .lock()
                .unwrap()
                .contains(&Read::Exclusions(SESSION, Some(PROJECT)))
        );
    }
}

#[tokio::test]
async fn unresolved_qualified_skill_blocks_with_discovery_context() {
    let context = blocked(
        call("gobby:synthetic-missing", "", Some(CATALOG), None).await,
        "Unknown Gobby skill",
    );
    assert!(context.starts_with("Unknown Gobby skill 'synthetic-missing'."));
    assert!(context.contains("/gobby synthetic-index"));
    assert!(context.ends_with("Discover installed skills with list_skills on gobby-skills."));
}

#[tokio::test]
async fn canonical_router_operator_request_produces_only_an_activation_directive() {
    for (args, tool) in [
        ("agents synthetic-role", "apply_agent_definition"),
        ("persona synthetic-role", "apply_persona"),
    ] {
        let context = blocked(call("gobby", args, Some(CATALOG), None).await, ROUTER);
        assert!(context.contains(tool));
        assert!(context.contains("\"agent\": \"synthetic-role\""));
        assert!(!context.contains("User arguments:"));
    }
}

#[tokio::test]
async fn bad_catalog_and_expected_direct_resolution_failure_are_unavailable() {
    let source = Fixture {
        unavailable: true,
        ..Fixture::default()
    };
    for catalog in [None, Some("{}"), Some("invalid")] {
        assert_eq!(
            call("gobby:synthetic-visible", "", catalog, Some(&source))
                .await
                .unwrap_err(),
            SkillInterceptionError::Unavailable
        );
    }
    assert!(source.reads.lock().unwrap().is_empty());
    assert_eq!(
        call("synthetic-visible", "", None, Some(&source))
            .await
            .unwrap_err(),
        SkillInterceptionError::Unavailable
    );
}

#[tokio::test]
async fn handler_faults_propagate_and_use_only_admitted_coordinates() {
    let source = Fixture {
        exclusions_fail: true,
        ..Fixture::default()
    };
    assert_eq!(
        call("gobby", "help", Some(CATALOG), Some(&source))
            .await
            .unwrap_err(),
        SkillInterceptionError::Unreadable(handler_fault())
    );
    assert_eq!(
        *source.reads.lock().unwrap(),
        [
            Read::Installed(Some(PROJECT), true),
            Read::Exclusions(SESSION, Some(PROJECT))
        ]
    );
}

struct Described;

impl SkillMetadataSource for Described {
    fn installed(
        &self,
        _project: Option<Uuid>,
        _require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        let described = |name: &str, description: String| InstalledSkill {
            name: name.into(),
            description,
            internal: false,
            metadata: None,
        };
        Box::pin(async move {
            Ok(vec![
                described(
                    "synthetic-hyphen",
                    format!("{}alpha-beta-gamma-delta-epsilon", "word ".repeat(22)),
                ),
                described(
                    "synthetic-prefix",
                    "Run $gobby plan, not $gobbyx or a/gobby.".into(),
                ),
            ])
        })
    }

    fn exclusions(
        &self,
        _session: Uuid,
        _project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// The Skill-tool menu shares Python's description shortening with the prompt menu.
#[tokio::test]
async fn menu_descriptions_shorten_like_python() {
    let input = Map::from_iter([("skill".into(), json!("gobby"))]);
    let context = blocked(
        resolve_skill(&input, None, None, Some(CATALOG), Some(&Described)).await,
        ROUTER,
    );
    let lines: Vec<_> = context.lines().collect();
    for expected in [
        format!(
            "- `/gobby synthetic-hyphen` — {}alpha-…",
            "word ".repeat(22)
        ),
        "- `/gobby synthetic-prefix` — Run /gobby plan, not $gobbyx or a/gobby.".into(),
    ] {
        assert!(lines.contains(&expected.as_str()), "{expected}\n{context}");
    }
}
