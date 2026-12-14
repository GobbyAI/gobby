use anyhow::Result;
use gobby_agents::activation_reads::{ActivationReadError, ActivationRows, read_activation_rows};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::db::{PROJECT, SESSION, batch, with_db};

const OTHER_PROJECT: Uuid = Uuid::from_u128(0x330000000000400080000000000000a1);

async fn read(pool: &Pool, session_id: Uuid) -> Result<ActivationRows> {
    pool.transaction(None, async |txn| {
        Ok(read_activation_rows(txn, session_id).await?)
    })
    .await
}

#[test]
fn rules_come_from_every_project() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'fixture-other');
                 INSERT INTO rule_definitions (id, project_id, name, source, enabled, deleted_at, definition_json)
                 VALUES (gen_random_uuid(), '{PROJECT}', 'fixture-rule-z', 'project', true, NULL, '{{}}'),
                        (gen_random_uuid(), NULL, 'fixture-rule-b', 'custom', true, NULL, '{{}}'),
                        (gen_random_uuid(), '{OTHER_PROJECT}', 'fixture-rule-a', 'project', true, NULL, '{{}}'),
                        (gen_random_uuid(), NULL, 'fixture-rule-disabled', 'custom', false, NULL, '{{}}'),
                        (gen_random_uuid(), NULL, 'fixture-rule-deleted', 'custom', true, now(), '{{}}');"
            ),
        )
        .await?;
        let rows = read(&pool, SESSION).await?;
        let rules: Vec<_> = rows
            .rules()
            .iter()
            .map(|rule| (rule.name, rule.source))
            .collect();
        assert_eq!(
            rules,
            [
                ("fixture-rule-a", "project"),
                ("fixture-rule-b", "custom"),
                ("fixture-rule-z", "project"),
            ],
            "enabled live rules from every scope, ordered by name"
        );
        Ok(())
    })
}

#[test]
fn skills_are_the_first_fifty_global_rows() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!(
                "INSERT INTO skills (id, name, description, content, enabled, source_type)
                 SELECT gen_random_uuid(), 'fixture-skill-' || lpad(i::text, 2, '0'),
                        'Fixture description', 'Fixture content', i <> 0,
                        CASE WHEN i = 0 THEN 'local' END
                 FROM generate_series(50, 0, -1) AS i;
                 INSERT INTO skills (id, name, description, content, project_id, deleted_at)
                 VALUES (gen_random_uuid(), 'fixture-skill-00-project', 'Fixture description', 'Fixture content', '{PROJECT}', NULL),
                        (gen_random_uuid(), 'fixture-skill-00-deleted', 'Fixture description', 'Fixture content', NULL, now());"
            ),
        )
        .await?;
        let rows = read(&pool, SESSION).await?;
        let skills = rows.skills();
        let names: Vec<_> = skills.iter().map(|skill| skill.name).collect();
        let expected: Vec<_> = (0..50).map(|i| format!("fixture-skill-{i:02}")).collect();
        assert_eq!(
            names, expected,
            "first fifty global live skills, including the disabled skill"
        );
        assert_eq!(skills[0].source_type, "local");
        assert_eq!(skills[1].source_type, "");
        Ok(())
    })
}

#[test]
fn variables_follow_the_sessions_project() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!(
                "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'fixture-other');
                 INSERT INTO session_variable_defaults
                    (id, project_id, name, source, enabled, deleted_at, tags, default_value)
                 VALUES (gen_random_uuid(), '{PROJECT}', 'fixture-shared', 'project', true, NULL, '[7]', '2'),
                        (gen_random_uuid(), NULL, 'fixture-shared', 'custom', true, NULL, NULL, '1'),
                        (gen_random_uuid(), NULL, 'fixture-global', 'custom', true, NULL, NULL, 'true'),
                        (gen_random_uuid(), '{PROJECT}', 'fixture-own', 'project', true, NULL, NULL, '3'),
                        (gen_random_uuid(), '{OTHER_PROJECT}', 'fixture-other', 'project', true, NULL, NULL, '4'),
                        (gen_random_uuid(), NULL, 'fixture-disabled', 'custom', false, NULL, NULL, '5'),
                        (gen_random_uuid(), NULL, 'fixture-deleted', 'custom', true, now(), NULL, '6');"
            ),
        )
        .await?;
        let rows = read(&pool, SESSION).await?;
        let variables = rows.variables();
        let mut names: Vec<_> = variables.iter().map(|row| (row.name, row.source)).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                ("fixture-global", "custom"),
                ("fixture-own", "project"),
                ("fixture-shared", "custom"),
                ("fixture-shared", "project"),
            ],
            "global and own project variable rows, including both shared names"
        );
        assert!(variables.iter().all(|row| row.definition.is_null()));
        assert!(variables.iter().any(|row| row.name == "fixture-shared"
            && row.source == "project"
            && row.tags == ["7"]));
        assert_eq!(
            Value::Object(rows.defaults),
            json!({"fixture-global": true, "fixture-own": 3, "fixture-shared": 2})
        );

        let rows = read(&pool, Uuid::nil()).await?;
        let mut names: Vec<_> = rows.variables().iter().map(|row| row.name).collect();
        names.sort_unstable();
        assert_eq!(names, ["fixture-global", "fixture-shared"]);
        assert_eq!(
            Value::Object(rows.defaults),
            json!({"fixture-global": true, "fixture-shared": 1})
        );
        Ok(())
    })
}

#[test]
fn stored_row_shapes_decode_as_python_reads_them() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            r#"INSERT INTO rule_definitions (id, name, definition_json, tags)
               VALUES (gen_random_uuid(), 'fixture-shape-a', 'null', NULL),
                      (gen_random_uuid(), 'fixture-shape-b', '[]', '[true, null, 7, "fixture-tag"]'),
                      (gen_random_uuid(), 'fixture-shape-c', to_jsonb('{"fixture":1}'::text), to_jsonb('["fixture-embedded"]'::text)),
                      (gen_random_uuid(), 'fixture-shape-d', '{"fixture":2}', '{}');
               INSERT INTO skills (id, name, description, content, metadata, allowed_tools)
               SELECT gen_random_uuid(), name, 'Fixture description', 'Fixture content', metadata,
                      to_jsonb('fixture-invalid'::text)
               FROM (VALUES
                   ('fixture-meta-a', '{"tags":{"fixture":1}}'::jsonb),
                   ('fixture-meta-b', '[true, 7]'::jsonb),
                   ('fixture-meta-c', to_jsonb('{"fixture":2}'::text)),
                   ('fixture-meta-d', to_jsonb('fixture-invalid'::text)),
                   ('fixture-meta-e', to_jsonb(''::text)),
                   ('fixture-meta-f', NULL),
                   ('fixture-meta-g', 'null'::jsonb),
                   ('fixture-meta-h', 'false'::jsonb),
                   ('fixture-meta-i', '0'::jsonb),
                   ('fixture-meta-j', to_jsonb('17'::text))
               ) AS fixture(name, metadata);"#,
        )
        .await?;
        let rows = read(&pool, SESSION).await?;
        let rules: Vec<_> = rows
            .rules()
            .iter()
            .map(|row| (row.name, row.tags, row.definition))
            .collect();
        assert_eq!(
            rules,
            [
                ("fixture-shape-a", &[][..], &json!({})),
                (
                    "fixture-shape-b",
                    &["True", "None", "7", "fixture-tag"].map(String::from)[..],
                    &json!({})
                ),
                (
                    "fixture-shape-c",
                    &[String::from("fixture-embedded")][..],
                    &json!({"fixture": 1})
                ),
                ("fixture-shape-d", &[][..], &json!({"fixture": 2})),
            ],
            "stored rule tags and bodies decode like Python"
        );
        let metadata: Vec<_> = rows.skills().iter().map(|row| row.metadata).collect();
        assert_eq!(
            metadata,
            [
                &json!({"tags": {"fixture": 1}}),
                &json!([true, 7]),
                &json!({"fixture": 2}),
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &json!(17),
            ]
        );

        for (column, accepted) in [
            ("metadata", "'0'"),
            ("allowed_tools", "to_jsonb('fixture-invalid'::text)"),
        ] {
            for malformed in ["true", "-7"] {
                batch(
                    &pool,
                    &format!(
                        "UPDATE skills SET {column} = '{malformed}' WHERE name = 'fixture-meta-i'"
                    ),
                )
                .await?;
                let result = read(&pool, SESSION).await;
                assert!(
                    matches!(
                        result,
                        Err(error) if matches!(
                            error.downcast_ref::<ActivationReadError>(),
                            Some(ActivationReadError::MalformedSkillRow { skill })
                                if skill == "fixture-meta-i"
                        )
                    ),
                    "truthy scalar {column} fails the read with the skill name"
                );
            }
            batch(
                &pool,
                &format!("UPDATE skills SET {column} = {accepted} WHERE name = 'fixture-meta-i'"),
            )
            .await?;
        }
        Ok(())
    })
}
