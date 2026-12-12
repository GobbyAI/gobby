use gobby_templates::sync::rules::sync_embedded_rules;
use gobby_workflows::definitions::RuleDefinitionBody;
use serde_json::Value;

#[path = "support/condition_cases.rs"]
mod condition_cases;
mod support;

use condition_cases::{ConditionCompiler, bundled_agent_conditions, subject};
use support::{fixture_pool, fixture_runtime, migrated_database};

#[test]
fn every_bundled_condition_compiles() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = fixture_pool(db.url());
    let rows = fixture_runtime().block_on(async {
        let report = sync_embedded_rules(&pool).await;
        assert!(report.errors.is_empty(), "{report:?}");
        pool.get().await.expect("connect to isolated registry").query(
            "SELECT name, definition_json::text FROM rule_definitions WHERE deleted_at IS NULL ORDER BY name",
            &[],
        ).await.expect("read published rows")
    });

    let mut compiler = subject();
    let mut failures = Vec::new();
    let mut rule_conditions = 0;
    for row in rows {
        let name: &str = row.get(0);
        let body: Value = serde_json::from_str(row.get(1)).expect("persisted rule JSON");
        let body =
            RuleDefinitionBody::parse(&body).unwrap_or_else(|error| panic!("{name}: {error}"));
        let sources = body
            .when
            .iter()
            .map(|source| ("when".to_owned(), source.as_str()))
            .chain(body.effects.iter().enumerate().flat_map(|(index, effect)| {
                [
                    ("when", effect.when.as_deref()),
                    ("recovery_when", effect.recovery_when.as_deref()),
                ]
                .into_iter()
                .filter_map(move |(field, value)| {
                    value.map(|source| (format!("effects[{index}].{field}"), source))
                })
            }));
        for (field, source) in sources {
            rule_conditions += 1;
            if let Err(error) = compiler.compile_rule(body.event, source) {
                failures.push(format!("rule {name}, {field}: {error}"));
            }
        }
    }
    assert!(rule_conditions > 0, "no bundled rule conditions discovered");
    let agents = bundled_agent_conditions();
    assert!(!agents.is_empty(), "no bundled step conditions discovered");
    for (path, source) in &agents {
        if let Err(error) = compiler.compile(source) {
            failures.push(format!("{path}: {error}"));
        }
    }
    assert_eq!(
        compiler.count(),
        rule_conditions + agents.len(),
        "compiler invoked for every discovered field"
    );
    assert!(
        failures.is_empty(),
        "bundled condition compilation failed:\n{}",
        failures.join("\n")
    );
}
