use std::collections::BTreeSet;
use std::time::Duration;

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_templates::landed_import::{
    retire_landed_agents, retire_landed_rules, retire_landed_variables, upsert_landed_agent,
    upsert_landed_rule_file, upsert_landed_variable,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

const PROJECT: &str = "7f3c0b6e-1d2a-4c55-9e10-00000000c7b1";
const OTHER: &str = "7f3c0b6e-1d2a-4c55-9e10-00000000c7b2";
const IMPORT_TAG: &str = "project-workflow-import";

type VariableRow = (Option<String>, String, String, Option<String>, String);
type RuleRow = (String, String, Option<String>, Option<String>);

struct Fixture {
    runtime: Runtime,
    pool: Pool,
    client: Client,
    _database: RunDatabase,
}

impl Fixture {
    fn start() -> Self {
        let url = database_url_for_tests().expect("order must provide an isolated database URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("validate isolated hub");
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("create isolated definition database");
        let mut client = connect_readwrite_without_grant(database.url()).expect("connect fixture");
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES
               ($1::text::uuid, 'landed-import project'), ($2::text::uuid, 'other project')",
                &[&PROJECT, &OTHER],
            )
            .expect("seed admitted projects");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-landed-import-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("open isolated pool");
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        Self {
            runtime,
            pool,
            client,
            _database: database,
        }
    }

    fn variables(&mut self) -> Vec<VariableRow> {
        self.client
            .query(
                "SELECT project_id::text, id::text, source, tags::text, default_value::text
             FROM session_variable_defaults
             WHERE name = 'fixture-variable' AND deleted_at IS NULL
             ORDER BY project_id NULLS FIRST",
                &[],
            )
            .expect("read exact variable rows")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
            .collect()
    }

    fn rules(&mut self) -> Vec<RuleRow> {
        self.client
            .query(
                "SELECT name, source, tags::text, definition_json->>'group' FROM rule_definitions
             WHERE name LIKE 'fixture-%' AND deleted_at IS NULL ORDER BY name",
                &[],
            )
            .expect("read rule rows")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect()
    }
}

fn extract_nothing(_: &str) -> Vec<String> {
    Vec::new()
}

fn rule() -> Value {
    json!({"event":"before_tool","effect":{"type":"block","reason":"fixture reason"}})
}

#[test]
fn exact_project_variable_write_preserves_global_row_and_project_identity() {
    let mut fixture = Fixture::start();
    for (project, value) in [(None, "global"), (Some(PROJECT), "project")] {
        fixture
            .runtime
            .block_on(upsert_landed_variable(
                &fixture.pool,
                project,
                json!({"type":"variable","name":"fixture-variable","value":value}),
                extract_nothing,
            ))
            .expect("import variable");
    }
    let before = fixture.variables();
    assert_eq!(before.len(), 2, "one global and one exact project row");
    fixture
        .runtime
        .block_on(upsert_landed_variable(
            &fixture.pool,
            Some(PROJECT),
            json!({"type":"variable","variable":"fixture-variable","value":false}),
            extract_nothing,
        ))
        .expect("refresh the project variable in place");
    let after = fixture.variables();
    assert_eq!(after.len(), 2);
    assert_eq!(after[0], before[0]);
    assert_eq!(after[0].0, None);
    assert_eq!(after[1].0.as_deref(), Some(PROJECT));
    assert_eq!(after[1].1, before[1].1);
    assert_eq!(after[1].2, "installed");
    assert!(
        after[1]
            .3
            .as_deref()
            .is_some_and(|tags| tags.contains(IMPORT_TAG))
    );
    assert_eq!(after[1].4, "false");
}

#[test]
fn agent_import_uses_installed_project_provenance() {
    let mut fixture = Fixture::start();
    fixture
        .runtime
        .block_on(upsert_landed_agent(
            &fixture.pool,
            Some(PROJECT),
            json!({"type":"agent","name":"fixture-agent","description":"An imported agent",
                   "workflows":{"rule_selectors":{}},"prompts":{"agent":"Fixture agent prompt"}}),
            extract_nothing,
        ))
        .expect("import typed agent definition");
    let row = fixture
        .client
        .query_opt(
            "SELECT project_id::text, source, tags::text, description FROM agent_definitions
         WHERE name = 'fixture-agent' AND deleted_at IS NULL",
            &[],
        )
        .expect("read agent state")
        .expect("agent row was published");
    assert_eq!(row.get::<_, String>(0), PROJECT);
    assert_eq!(row.get::<_, String>(1), "installed");
    assert!(row.get::<_, String>(2).contains(IMPORT_TAG));
    assert_eq!(row.get::<_, String>(3), "An imported agent");
}

#[test]
fn typed_validation_rejects_invalid_agent_and_variable_documents() {
    let mut fixture = Fixture::start();
    let agent = fixture
        .runtime
        .block_on(upsert_landed_agent(
            &fixture.pool,
            Some(PROJECT),
            json!({"type":"agent","name":"fixture-invalid","step_workflow":7,
                   "workflows":{"rule_selectors":{}},"prompts":{"agent":"Fixture agent prompt"}}),
            extract_nothing,
        ))
        .expect_err("non-object step workflow is invalid");
    let variable = fixture
        .runtime
        .block_on(upsert_landed_variable(
            &fixture.pool,
            Some(PROJECT),
            json!({"type":"variable","name":"fixture-variable","description":[]}),
            extract_nothing,
        ))
        .expect_err("non-string variable description is invalid");
    assert_eq!(agent.class(), DomainErrorClass::Validation);
    assert!(agent.message().contains("step_workflow"));
    assert_eq!(variable.class(), DomainErrorClass::Validation);
    assert!(fixture.variables().is_empty());
    let agent_count: i64 = fixture
        .client
        .query_one(
            "SELECT count(*) FROM agent_definitions WHERE name = 'fixture-invalid'",
            &[],
        )
        .expect("read agent count")
        .get(0);
    assert_eq!(agent_count, 0);
}

#[test]
fn single_document_refuses_a_different_kind_in_global_fallback() {
    let mut fixture = Fixture::start();
    fixture
        .client
        .execute(
            "INSERT INTO rule_definitions (id, name, definition_json, source)
         VALUES (gen_random_uuid(), 'fixture-variable', '{}', 'installed')",
            &[],
        )
        .expect("seed a live global rule");
    let error = fixture
        .runtime
        .block_on(upsert_landed_variable(
            &fixture.pool,
            Some(PROJECT),
            json!({"type":"variable","name":"fixture-variable","value":7}),
            extract_nothing,
        ))
        .expect_err("global fallback belongs to a rule");
    assert!(error.message().contains("fixture-variable"));
    assert!(fixture.variables().is_empty());
}

#[test]
fn named_rule_is_published_in_its_exact_scope() {
    let mut fixture = Fixture::start();
    let mut body = rule();
    body["type"] = json!("rule");
    body["name"] = json!("fixture-named");
    fixture
        .runtime
        .block_on(upsert_landed_rule_file(
            &fixture.pool,
            Some(PROJECT),
            body,
            extract_nothing,
            |_, _| Box::pin(async { true }),
        ))
        .expect("import named rule");
    let row = fixture
        .client
        .query_opt(
            "SELECT project_id::text, source, tags::text FROM rule_definitions
         WHERE name = 'fixture-named' AND deleted_at IS NULL",
            &[],
        )
        .expect("read named rule")
        .expect("exact project rule created");
    assert_eq!(row.get::<_, String>(0), PROJECT);
    assert_eq!(row.get::<_, String>(1), "installed");
    assert!(row.get::<_, String>(2).contains(IMPORT_TAG));
}

#[test]
fn grouped_rule_file_writes_all_members_with_defaults_and_allows_cross_kind_names() {
    let mut fixture = Fixture::start();
    fixture
        .client
        .execute(
            "INSERT INTO session_variable_defaults (id, name, source)
         VALUES (gen_random_uuid(), 'fixture-first', 'installed')",
            &[],
        )
        .expect("seed a live variable with a grouped rule's name");
    fixture.runtime.block_on(upsert_landed_rule_file(
        &fixture.pool, Some(PROJECT),
        json!({"group":"fixture-group","tags":["fixture-file"],"rules":{"fixture-first":rule(),"fixture-second":rule()}}),
        extract_nothing,
        |_, _| Box::pin(async { true }),
    )).expect("import grouped rule file");
    let stored = fixture.rules();
    assert_eq!(
        stored.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
        ["fixture-first", "fixture-second"]
    );
    for (_, source, tags, group) in stored {
        assert_eq!(source, "installed");
        let tags = tags.expect("project and file tags persisted");
        assert!(tags.contains(IMPORT_TAG));
        assert!(tags.contains("fixture-file"));
        assert_eq!(group.as_deref(), Some("fixture-group"));
    }
}

#[test]
fn invalid_grouped_rule_file_leaves_earlier_members_unmodified() {
    let mut fixture = Fixture::start();
    fixture.runtime.block_on(upsert_landed_rule_file(
        &fixture.pool, Some(PROJECT),
        json!({"rules":{"fixture-a-valid":rule(),"fixture-z-invalid":{"event":"before_tool","priority":"invalid"}}}),
        extract_nothing,
        |_, _| Box::pin(async { true }),
    )).expect_err("reject the entire grouped file");
    assert!(
        fixture.rules().is_empty(),
        "zero writes before full validation"
    );
}

#[test]
fn global_bundled_template_requires_explicit_override_even_with_a_project_shadow() {
    let mut fixture = Fixture::start();
    fixture.client.execute(
        "INSERT INTO session_variable_defaults (id, project_id, name, default_value, source, tags)
         VALUES (gen_random_uuid(), NULL, 'fixture-variable', '1', 'installed', '[\"gobby\"]'),
                (gen_random_uuid(), $1::text::uuid, 'fixture-variable', '2', 'installed', '[]')",
        &[&PROJECT],
    ).expect("seed a bundle and an exact project shadow");
    let before = fixture.variables();
    let import = json!({"type":"variable","name":"fixture-variable","value":3});
    fixture
        .runtime
        .block_on(upsert_landed_variable(
            &fixture.pool,
            Some(PROJECT),
            import.clone(),
            extract_nothing,
        ))
        .expect_err("project shadow cannot conceal bundled override requirement");
    assert_eq!(fixture.variables(), before);
    let mut import = import;
    import["override"] = json!(true);
    fixture
        .runtime
        .block_on(upsert_landed_variable(
            &fixture.pool,
            Some(PROJECT),
            import,
            extract_nothing,
        ))
        .expect("explicit bundled override");
    let after = fixture.variables();
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1].1, before[1].1);
    assert_eq!(after[1].4, "3");
}

#[test]
fn project_retirement_preserves_other_scopes_db_only_bundled_and_on_disk_rows() {
    let mut fixture = Fixture::start();
    for (table, extra_columns, extra_values) in [
        ("agent_definitions", ", definition_json", ", '{}'"),
        ("rule_definitions", ", definition_json", ", '{}'"),
        ("session_variable_defaults", "", ""),
    ] {
        let sql = format!(
            "INSERT INTO {table} (id, name, project_id, source, tags{extra_columns})
             SELECT gen_random_uuid(), seed.name, seed.scope::uuid, seed.source, seed.tags::jsonb{extra_values}
             FROM (VALUES
                ('retire-absent', $1, 'installed', '[\"project-workflow-import\"]'),
                ('retire-on-disk', $1, 'installed', '[\"project-workflow-import\"]'),
                ('retire-db-only', $1, 'installed', '[]'),
                ('retire-custom', $1, 'custom', '[\"project-workflow-import\"]'),
                ('retire-bundled', $1, 'installed', '[\"gobby\",\"project-workflow-import\"]'),
                ('retire-other', $2, 'installed', '[\"project-workflow-import\"]'),
                ('retire-global', NULL, 'installed', '[\"project-workflow-import\"]')
             ) AS seed(name, scope, source, tags)"
        );
        fixture
            .client
            .execute(&sql, &[&PROJECT, &OTHER])
            .expect("seed retirement ownership matrix");
    }
    let keep = BTreeSet::from(["retire-on-disk".to_owned()]);
    let retired = fixture.runtime.block_on(async {
        [
            retire_landed_agents(&fixture.pool, PROJECT, &keep)
                .await
                .expect("retire agents"),
            retire_landed_rules(&fixture.pool, PROJECT, &keep)
                .await
                .expect("retire rules"),
            retire_landed_variables(&fixture.pool, PROJECT, &keep)
                .await
                .expect("retire variables"),
        ]
    });
    assert_eq!(retired, [1, 1, 1]);
    let deleted: Vec<_> = fixture.client.query(
        "SELECT name FROM agent_definitions WHERE name LIKE 'retire-%' AND deleted_at IS NOT NULL
         UNION ALL SELECT name FROM rule_definitions WHERE name LIKE 'retire-%' AND deleted_at IS NOT NULL
         UNION ALL SELECT name FROM session_variable_defaults WHERE name LIKE 'retire-%' AND deleted_at IS NOT NULL",
        &[],
    ).expect("verify soft-deleted rows").iter().map(|row| row.get::<_, String>(0)).collect();
    assert_eq!(deleted, ["retire-absent", "retire-absent", "retire-absent"]);
}

#[test]
fn empty_project_inventory_with_no_candidates_is_a_noop() {
    let fixture = Fixture::start();
    let names = BTreeSet::new();
    fixture.runtime.block_on(async {
        assert_eq!(
            retire_landed_agents(&fixture.pool, PROJECT, &names)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            retire_landed_rules(&fixture.pool, PROJECT, &names)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            retire_landed_variables(&fixture.pool, PROJECT, &names)
                .await
                .unwrap(),
            0
        );
    });
}

#[test]
fn grouped_rule_import_preserves_live_project_rows_without_sync_ownership() {
    let mut fixture = Fixture::start();
    fixture.client.execute(
        "INSERT INTO rule_definitions (id, project_id, name, description, definition_json, source, tags)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-db-only', 'keep this', '{}', 'installed', '[\"db-only\"]')",
        &[&PROJECT],
    ).expect("seed a live project rule without sync ownership");
    let before = fixture.rules();
    fixture
        .runtime
        .block_on(upsert_landed_rule_file(
            &fixture.pool,
            Some(PROJECT),
            json!({"rules":{"fixture-db-only":rule(),"fixture-new":rule()}}),
            extract_nothing,
            |_, _| Box::pin(async { true }),
        ))
        .expect("publish the unclaimed name and leave the DB-only row alone");
    let after = fixture.rules();
    assert_eq!(before.len(), 1);
    assert_eq!(after.len(), 2);
    assert_eq!(after.first(), before.first());
    assert_eq!(after[1].0, "fixture-new");
    assert!(
        after[1]
            .2
            .as_deref()
            .is_some_and(|tags| tags.contains(IMPORT_TAG))
    );
}

#[test]
fn landed_agents_and_variables_enforce_the_configured_regex_cap() {
    let mut fixture = Fixture::start();
    fixture
        .client
        .execute(
            "INSERT INTO config_store (key, value) VALUES ($1, '3')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&gobby_core::config::regex_cap::KEY],
        )
        .expect("set a short regex cap in the isolated fixture");
    let outcomes = fixture.runtime.block_on(async {
        [
            upsert_landed_agent(
                &fixture.pool,
                Some(PROJECT),
                json!({"type":"agent","name":"fixture-oversize-agent","description":"fixture expression",
                       "workflows":{"rule_selectors":{}},"prompts":{"agent":"Fixture agent prompt"}}),
                |text| if text == "fixture expression" { vec!["abcd".to_owned()] } else { Vec::new() },
            ).await,
            upsert_landed_variable(
                &fixture.pool,
                Some(PROJECT),
                json!({"type":"variable","name":"fixture-oversize-variable","value":{"regex":"abcd"}}),
                extract_nothing,
            ).await,
        ]
    });
    for outcome in outcomes {
        let error = outcome.expect_err("reject the oversize pattern before writing a row");
        assert_eq!(error.class(), DomainErrorClass::Validation);
        assert!(
            error
                .message()
                .contains("regex length 4 exceeds configured cap 3")
        );
    }
    let published: i64 = fixture.client.query_one(
        "SELECT (SELECT count(*) FROM agent_definitions WHERE name = 'fixture-oversize-agent')
              + (SELECT count(*) FROM session_variable_defaults WHERE name = 'fixture-oversize-variable')",
        &[],
    ).expect("read the rejected names").get(0);
    assert_eq!(published, 0);
}
