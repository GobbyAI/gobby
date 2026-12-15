//! Pair 4A: rule tags from the stored `rule_definitions.tags` column, and which optional
//! notes an unbound, named-unresolved or named-resolved session applies
//! (`src/gobby/storage/definitions/rules.py:70-106`,
//! `src/gobby/workflows/engine/rule_selection.py:110-173`, `selectors.py:162-168`).

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_templates::{
    AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision, AgentRuleSelectorData,
};
use gobby_workflows::definitions::{
    RuleDefinitionSource, RuleDefinitionsCache, RuleRepository, RuleTriggerEvent, StoredRule,
};
use gobby_workflows::engine::compiled::RevisionVector;
use serde_json::json;
use uuid::Uuid;

mod support;
use support::{fixture_pool, fixture_runtime, migrated_database};

#[path = "support/selection_seams.rs"]
mod selection_seams;
use selection_seams::*;

#[test]
fn tags_column_reaches_the_stored_row() {
    let Some(run) = migrated_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to fixture");
    // The body carries a decoy `tags` key: the row's tags come from the column alone.
    let definition = json!({
        "event": "turn_end",
        "tags": ["decoy"],
        "effects": [{"type": "set_variable", "variable": "note_seen", "value": true}],
    })
    .to_string();
    for (id, name, tags) in [
        (
            1_u128,
            "fixture-tagged",
            Some(r#"["sample-b", "sample-a"]"#),
        ),
        (2, "fixture-untagged", None),
    ] {
        client
            .execute(
                "INSERT INTO rule_definitions (id, name, priority, definition_json, tags)
                 VALUES ($1, $2, 10, $3::text::jsonb, $4::text::jsonb)",
                &[&Uuid::from_u128(id), &name, &definition, &tags],
            )
            .expect("seed rule row");
    }
    drop(client);
    let pool = fixture_pool(run.url());
    let rows = fixture_runtime().block_on(async {
        RuleRepository::new(std::sync::Arc::new(pool))
            .load(&[RuleTriggerEvent::TurnEnd], None)
            .await
            .expect("global scope")
    });
    assert_eq!(rows.len(), 2);
    assert_eq!(stored_tags(&rows[0]), ["sample-b", "sample-a"]);
    assert_eq!(stored_tags(&rows[1]), Vec::<String>::new());
    assert_eq!(rows[0].project_id, None);
}

#[tokio::test]
async fn tags_survive_the_cache_and_the_compiled_row() {
    let tagged = || {
        vec![note(
            1,
            "fixture-tagged",
            10,
            None,
            false,
            Some(&["sample-b", "sample-a"]),
        )]
    };
    let cache = RuleDefinitionsCache::new(Rows::new(tagged()));
    let snapshot = cache
        .get(&[RuleTriggerEvent::TurnEnd], None)
        .await
        .expect("cached rows");
    assert_eq!(loaded_tags(&snapshot.rules[0]), ["sample-b", "sample-a"]);

    let load = compiler()
        .load(&Rows::new(tagged()), &[RuleTriggerEvent::TurnEnd], None)
        .await
        .expect("compiled rows");
    assert_eq!(compiled_tags(&load.rules[0]), ["sample-b", "sample-a"]);
}

#[tokio::test]
async fn absent_tags_read_as_empty() {
    let untagged = || vec![note(1, "fixture-untagged", 10, None, false, None)];
    let cache = RuleDefinitionsCache::new(Rows::new(untagged()));
    let snapshot = cache
        .get(&[RuleTriggerEvent::TurnEnd], None)
        .await
        .expect("cached rows");
    assert_eq!(loaded_tags(&snapshot.rules[0]), Vec::<String>::new());

    let load = compiler()
        .load(&Rows::new(untagged()), &[RuleTriggerEvent::TurnEnd], None)
        .await
        .expect("compiled rows");
    assert_eq!(compiled_tags(&load.rules[0]), Vec::<String>::new());
}

#[tokio::test]
async fn unbound_session_adds_default_tagged_notes() {
    let rows = Rows::new(notes());
    for agent_type in [None, Some(""), Some("default")] {
        assert_eq!(
            applied_notes(&rows, None, agent_type, None).await,
            ids(&[1, 2]),
            "baseline for agent type {agent_type:?}"
        );
    }
}

#[tokio::test]
async fn named_unresolved_session_keeps_only_mandatory_notes() {
    let rows = Rows::new(notes());
    let project = Uuid::from_u128(100);
    assert_eq!(
        applied_notes(&rows, Some(project), Some("fixture-agent"), None).await,
        ids(&[1])
    );
    assert_eq!(
        applied_notes(&rows, Some(foreign()), Some("fixture-agent"), None).await,
        ids(&[7, 1]),
        "a project's own notes apply only under the caller's project"
    );
}

#[tokio::test]
async fn named_resolved_session_selects_its_optional_notes() {
    let rows = Rows::new(notes());
    let pin = AgentDefinitionPin {
        identity: AgentDefinitionIdentity {
            id: "fixture-agent-id".to_owned(),
            name: "fixture-agent".to_owned(),
            project_id: None,
            step_workflow_id: None,
        },
        revision: AgentRegistryRevision {
            agents: 2,
            agent_step_workflows: 3,
        },
        definition_hash: "00".to_owned(),
    };
    let selectors = AgentRuleSelectorData {
        include: vec!["tag:sample-*".to_owned()],
        exclude: vec![
            "name:fixture-skipped-note".to_owned(),
            "name:fixture-mandatory".to_owned(),
        ],
    };
    let explicit: &[&str] = &["fixture-explicit-note"];
    assert_eq!(
        applied_notes(
            &rows,
            None,
            Some("fixture-agent"),
            Some((&pin, &selectors, explicit))
        )
        .await,
        ids(&[1, 3, 5])
    );
}

#[tokio::test]
async fn same_revision_vector_reuses_and_each_component_reloads() {
    let rows = Rows::new(notes());
    let rules = compiler();
    rules
        .load(&rows, &[RuleTriggerEvent::TurnEnd], None)
        .await
        .expect("first load");
    rules
        .load(&rows, &[RuleTriggerEvent::TurnEnd], None)
        .await
        .expect("same vector");
    assert_eq!(rows.loads(), 1, "the same vector reuses the compiled rows");
    let changes = [
        (
            "rules",
            RevisionVector {
                rules: 2,
                agents: 2,
                step_workflows: 3,
            },
        ),
        (
            "agents",
            RevisionVector {
                rules: 2,
                agents: 3,
                step_workflows: 3,
            },
        ),
        (
            "step_workflows",
            RevisionVector {
                rules: 2,
                agents: 3,
                step_workflows: 4,
            },
        ),
    ];
    for (loads, (component, revision)) in (2..).zip(changes) {
        rows.set_revision(revision);
        let load = rules
            .load(&rows, &[RuleTriggerEvent::TurnEnd], None)
            .await
            .expect("changed vector");
        assert_eq!(load.revision, revision);
        assert_eq!(rows.loads(), loads, "a {component} change reloads");
    }
}

#[test]
fn source_column_reaches_the_stored_row() {
    let Some(run) = migrated_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to fixture");
    // The body carries a decoy `source` key: the row's source comes from the column alone.
    let definition = json!({
        "event": "turn_end",
        "source": "project",
        "effects": [{"type": "set_variable", "variable": "note_seen", "value": true}],
    })
    .to_string();
    // An omitted column takes the stored default, which Python also reads for an empty value.
    client
        .execute(
            "INSERT INTO rule_definitions (id, name, priority, definition_json)
             VALUES ($1, 'fixture-default-source', 10, $2::text::jsonb)",
            &[&Uuid::from_u128(1), &definition],
        )
        .expect("seed default-source row");
    client
        .execute(
            "INSERT INTO rule_definitions (id, name, priority, definition_json, source)
             VALUES ($1, 'fixture-custom-source', 20, $2::text::jsonb, 'custom')",
            &[&Uuid::from_u128(2), &definition],
        )
        .expect("seed custom-source row");
    drop(client);
    let pool = fixture_pool(run.url());
    let rows = fixture_runtime().block_on(async {
        RuleRepository::new(std::sync::Arc::new(pool))
            .load(&[RuleTriggerEvent::TurnEnd], None)
            .await
            .expect("global scope")
    });
    assert_eq!(rows.len(), 2);
    assert_eq!(stored_source(&rows[0]).as_deref(), Some("installed"));
    assert_eq!(stored_source(&rows[1]).as_deref(), Some("custom"));
}

#[tokio::test]
async fn source_selectors_read_the_stored_source() {
    let rows = Rows::new(vec![
        sourced_note(1, "fixture-mandatory", 10, true, None, "installed"),
        sourced_note(2, "fixture-custom-note", 20, false, None, "custom"),
        sourced_note(3, "fixture-installed-note", 30, false, None, "installed"),
        sourced_note(
            4,
            "fixture-project-note",
            40,
            false,
            Some(&["sample-a"]),
            "project",
        ),
    ]);
    let pin = AgentDefinitionPin {
        identity: AgentDefinitionIdentity {
            id: "fixture-agent-id".to_owned(),
            name: "fixture-agent".to_owned(),
            project_id: None,
            step_workflow_id: None,
        },
        revision: AgentRegistryRevision {
            agents: 2,
            agent_step_workflows: 3,
        },
        definition_hash: "00".to_owned(),
    };
    // A source include adds the custom note; a source exclusion removes the project note its
    // tag include would add; the installed note matches neither.
    let selectors = AgentRuleSelectorData {
        include: vec!["source:custom".to_owned(), "tag:sample-*".to_owned()],
        exclude: vec!["source:project".to_owned()],
    };
    let explicit: &[&str] = &[];
    assert_eq!(
        applied_notes(
            &rows,
            None,
            Some("fixture-agent"),
            Some((&pin, &selectors, explicit))
        )
        .await,
        ids(&[1, 2])
    );
}

#[test]
fn malformed_tags_read_like_python_rows() {
    let Some(run) = migrated_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to fixture");
    let definition = json!({
        "event": "turn_end",
        "effects": [{"type": "set_variable", "variable": "note_seen", "value": true}],
    })
    .to_string();
    // Python's pool hands a stored array on as JSON text and a stored scalar as its value;
    // `decode_json_list` keeps only a list, read from that text or from a JSON string holding
    // list text, and renders each element with `str()`.
    for (id, name, priority, tags) in [
        (
            1_u128,
            "fixture-mixed-tags",
            10,
            r#"[7, "sample-a", true, null]"#,
        ),
        (2, "fixture-list-text-tags", 20, r#""[\"default\", 3]""#),
        (3, "fixture-string-tags", 30, r#""default""#),
        (4, "fixture-object-tags", 40, r#"{"tags": ["default"]}"#),
        (5, "fixture-number-tags", 50, "12"),
    ] {
        client
            .execute(
                "INSERT INTO rule_definitions (id, name, priority, definition_json, tags)
                 VALUES ($1, $2, $3, $4::text::jsonb, $5::text::jsonb)",
                &[&Uuid::from_u128(id), &name, &priority, &definition, &tags],
            )
            .expect("seed rule row");
    }
    drop(client);
    let pool = fixture_pool(run.url());
    let rows = fixture_runtime().block_on(async {
        RuleRepository::new(std::sync::Arc::new(pool))
            .load(&[RuleTriggerEvent::TurnEnd], None)
            .await
            .expect("global scope")
    });
    let tags: Vec<Vec<String>> = rows.iter().map(stored_tags).collect();
    assert_eq!(
        tags,
        [
            vec!["7", "sample-a", "True", "None"],
            vec!["default", "3"],
            vec![],
            vec![],
            vec![],
        ]
    );
}

fn foreign() -> Uuid {
    Uuid::from_u128(101)
}

fn notes() -> Vec<StoredRule> {
    vec![
        note(1, "fixture-mandatory", 10, None, true, None),
        note(
            2,
            "fixture-default-note",
            20,
            None,
            false,
            Some(&["default"]),
        ),
        note(
            3,
            "fixture-sample-note",
            30,
            None,
            false,
            Some(&["sample-a"]),
        ),
        note(
            4,
            "fixture-skipped-note",
            40,
            None,
            false,
            Some(&["sample-b"]),
        ),
        note(5, "fixture-explicit-note", 50, None, false, None),
        note(6, "fixture-untagged-note", 60, None, false, None),
        note(7, "fixture-foreign-note", 5, Some(foreign()), true, None),
    ]
}

fn ids(values: &[u128]) -> Vec<Uuid> {
    values.iter().copied().map(Uuid::from_u128).collect()
}
