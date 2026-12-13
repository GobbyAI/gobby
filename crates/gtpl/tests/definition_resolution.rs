//! The definition a name resolves to, and the names a session may activate
//! (`workflows/agent_resolver.py:89-142`).

mod database {
    use std::time::Duration;

    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::postgres_pool::{Pool, PoolSettings, Transaction, TransactionError};
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_templates::{
        Definition, DefinitionReadError, ResolvedDefinition, current_session_definition_choices,
        resolve_definition,
    };
    use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
    use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
    use postgres::Client;
    use serde_json::{Value, json};
    use tokio::runtime::{Builder, Runtime};
    use uuid::Uuid;

    const PROJECT: Uuid = Uuid::from_u128(0x7f3c_0b6e_1d2a_4c55_9e10_0000_0000_c7a1);
    const OTHER: Uuid = Uuid::from_u128(0x7f3c_0b6e_1d2a_4c55_9e10_0000_0000_c7a2);
    const INSERT: &str = "INSERT INTO agent_definitions \
         (id, project_id, name, enabled, definition_json, source) \
         VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, $4::text::jsonb, 'custom') \
         RETURNING id::text";

    fn isolated_database() -> Option<RunDatabase> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => {
                eprintln!("skipped: DATABASE_URL is not set");
                return None;
            }
            Err(error) => panic!("{error}"),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("DATABASE_URL names the isolated test hub");
        let identity = schema_identity();
        Some(
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
            .expect("start an isolated migrated agent database"),
        )
    }

    /// A body a session may activate, with `changes` over it.
    fn body(changes: Value) -> Value {
        let mut body = json!({
            "surfaces": ["persona"],
            "prompts": {"persona": "Fixture."},
            "workflows": {"rule_selectors": {"include": ["tag:fixture"]}},
        });
        for (key, value) in changes.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    }

    struct Fixture {
        client: Client,
        pool: Pool,
        runtime: Runtime,
    }

    impl Fixture {
        fn new(db: &RunDatabase) -> Self {
            let mut client = connect_readwrite_without_grant(db.url()).unwrap();
            for (id, name) in [(PROJECT, "fixture project"), (OTHER, "other project")] {
                client
                    .execute(
                        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                        &[&id.to_string(), &name],
                    )
                    .unwrap();
            }
            let pool = Pool::build(
                db.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-resolution-test".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap();
            Self {
                client,
                pool,
                runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            }
        }

        fn add(&mut self, project: Option<Uuid>, name: &str, enabled: bool, body: Value) -> String {
            let project = project.map(|id| id.to_string());
            self.client
                .query_one(INSERT, &[&project, &name, &enabled, &body.to_string()])
                .unwrap()
                .get(0)
        }

        /// The read's own answer. The pool reports a transaction with a failed statement as
        /// aborted, so the answer is taken before the transaction ends.
        fn read<T>(
            &self,
            read: impl AsyncFnOnce(&Transaction<'_>) -> Result<T, DefinitionReadError>,
        ) -> Result<T, DefinitionReadError> {
            let mut answer = None;
            let ended = self.runtime.block_on(async {
                self.pool
                    .transaction(None, async |txn| {
                        answer = Some(read(txn).await);
                        Ok::<_, TransactionError>(())
                    })
                    .await
            });
            answer.unwrap_or_else(|| panic!("the read did not run: {ended:?}"))
        }

        fn resolve(
            &self,
            name: &str,
            project: Option<Uuid>,
        ) -> Result<Definition, DefinitionReadError> {
            self.read(async |txn| resolve_definition(txn, name, project).await)
        }

        fn choices(&self, project: Option<Uuid>) -> Result<Vec<String>, DefinitionReadError> {
            self.read(async |txn| current_session_definition_choices(txn, project).await)
        }
    }

    fn found(answer: Result<Definition, DefinitionReadError>) -> ResolvedDefinition {
        match answer {
            Ok(Definition::Found(found)) => found,
            other => panic!("expected a definition: {other:?}"),
        }
    }

    /// A project's row answers ahead of the global one, disabled or not; another project's never.
    #[test]
    fn a_project_row_resolves_ahead_of_the_global_one() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let global = fixture.add(None, "fixture-both", true, body(json!({})));
        let project = fixture.add(Some(PROJECT), "fixture-both", false, body(json!({})));
        fixture.add(Some(OTHER), "fixture-other", true, body(json!({})));

        let answer = found(fixture.resolve("fixture-both", Some(PROJECT)));
        assert_eq!(answer.identity.id, project);
        assert_eq!(answer.identity.project_id, Some(PROJECT.to_string()));
        assert!(!answer.enabled);
        for scope in [Some(OTHER), None] {
            let answer = found(fixture.resolve("fixture-both", scope));
            assert_eq!(answer.identity.id, global, "{scope:?}");
            assert_eq!(answer.identity.project_id, None, "{scope:?}");
            assert!(answer.enabled, "{scope:?}");
        }
        for scope in [Some(PROJECT), None] {
            let answer = fixture.resolve("fixture-other", scope);
            assert!(matches!(answer, Ok(Definition::Missing)), "{answer:?}");
        }

        fixture
            .client
            .execute(
                "UPDATE agent_definitions SET deleted_at = now() WHERE id = $1::text::uuid",
                &[&project],
            )
            .unwrap();
        let answer = found(fixture.resolve("fixture-both", Some(PROJECT)));
        assert_eq!(answer.identity.id, global);
    }

    /// The row's identity and its step workflow come back with the body, whose provider is the
    /// stored one and whose missing name is the row's.
    #[test]
    fn a_resolved_definition_carries_its_row_and_step_workflow() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let parent = fixture.add(
            None,
            "fixture-steps",
            true,
            body(json!({"provider": "inherit"})),
        );
        let steps = json!([
            {
                "name": "begin",
                "transitions": [{"to": "finish", "when": "variables.get('ready')"}],
            },
            {"name": "finish"},
        ]);
        let child: String = fixture
            .client
            .query_one(
                "INSERT INTO agent_step_workflows \
                 (id, agent_definition_id, steps_json, exit_condition) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::jsonb, $3) \
                 RETURNING id::text",
                &[&parent, &steps.to_string(), &"current_step == 'finish'"],
            )
            .unwrap()
            .get(0);
        fixture.add(
            None,
            "fixture-named",
            true,
            body(json!({"name": "stored-name"})),
        );

        let answer = found(fixture.resolve("fixture-steps", None));
        assert_eq!(answer.identity.id, parent);
        assert_eq!(answer.identity.name, "fixture-steps");
        assert_eq!(answer.identity.step_workflow_id, Some(child));
        let resolved = answer.body.normalized();
        assert_eq!(resolved["name"], "fixture-steps");
        assert_eq!(resolved["provider"], "inherit");
        assert_eq!(resolved["step_workflow"]["steps"][0]["name"], "begin");
        assert_eq!(resolved["step_workflow"]["steps"][1]["name"], "finish");

        let answer = found(fixture.resolve("fixture-named", None));
        assert_eq!(answer.identity.name, "fixture-named");
        assert_eq!(answer.identity.step_workflow_id, None);
        assert_eq!(answer.body.normalized()["name"], "stored-name");
    }

    /// The retired key is its own error, ahead of a body that does not validate.
    #[test]
    fn a_terminal_backend_is_refused_ahead_of_an_invalid_body() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let retired = json!({"terminal_backend": "fixture", "workflows": 5});
        fixture.add(None, "fixture-retired", true, body(retired));
        fixture.add(None, "fixture-invalid", true, body(json!({"workflows": 5})));

        assert_eq!(
            fixture.resolve("fixture-retired", None).err(),
            Some(DefinitionReadError::RetiredTerminalBackend)
        );
        let invalid = fixture.resolve("fixture-invalid", None);
        assert!(matches!(invalid, Ok(Definition::Invalid)), "{invalid:?}");
        let missing = fixture.resolve("fixture-missing", None);
        assert!(matches!(missing, Ok(Definition::Missing)), "{missing:?}");
    }

    /// A stored body that is not an object reads as an empty one. The column is selected as text
    /// and parsed once (`agents.py:44-57`), so a JSON string that holds an object is no object.
    #[test]
    fn a_stored_body_that_is_not_an_object_is_decoded_as_python_decodes_it() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let empty = [
            ("fixture-null", Value::Null),
            ("fixture-array", json!([1])),
            ("fixture-number", json!(5)),
            ("fixture-text", json!("not JSON")),
            (
                "fixture-string-body",
                Value::String(body(json!({})).to_string()),
            ),
        ];
        for (name, stored) in empty {
            fixture.add(None, name, true, stored);
            let answer = fixture.resolve(name, None);
            assert!(
                matches!(answer, Ok(Definition::Invalid)),
                "{name}: {answer:?}"
            );
        }
        assert_eq!(fixture.choices(None), Ok(Vec::new()));
    }

    /// Only the row a name resolves to is read, so a global row that cannot be read does not fail
    /// the project row ahead of it. Tags nested past the JSON parser's depth limit fail a read.
    #[test]
    fn a_shadowed_row_that_cannot_be_read_does_not_fail_the_read() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let global = fixture.add(None, "fixture-both", true, body(json!({})));
        let project = fixture.add(Some(PROJECT), "fixture-both", true, body(json!({})));
        let tags = "[".repeat(200) + &"]".repeat(200);
        fixture
            .client
            .execute(
                "UPDATE agent_definitions SET tags = $1::text::jsonb WHERE id = $2::text::uuid",
                &[&tags, &global],
            )
            .unwrap();

        let answer = found(fixture.resolve("fixture-both", Some(PROJECT)));
        assert_eq!(answer.identity.id, project);
        assert_eq!(
            fixture.resolve("fixture-both", None).err(),
            Some(DefinitionReadError::Failed)
        );
    }

    /// A failed statement is an error of either read, never a missing definition or an empty list.
    #[test]
    fn a_failed_statement_fails_both_reads() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        fixture
            .client
            .batch_execute("ALTER TABLE agent_step_workflows RENAME TO fixture_moved")
            .unwrap();

        assert_eq!(
            fixture.resolve("fixture-any", None).err(),
            Some(DefinitionReadError::Failed)
        );
        assert_eq!(fixture.choices(None), Err(DefinitionReadError::Failed));
    }

    /// Both reads see what the caller's transaction has written and not committed.
    #[test]
    fn both_reads_see_the_callers_own_writes() {
        let Some(db) = isolated_database() else {
            return;
        };
        let fixture = Fixture::new(&db);
        let project = PROJECT.to_string();
        let written = body(json!({})).to_string();
        let (resolved, choices) = fixture
            .read(async |txn| {
                txn.query_one(INSERT, &[&project, &"fixture-new", &true, &written])
                    .await
                    .expect("the insert runs");
                let resolved = resolve_definition(txn, "fixture-new", Some(PROJECT)).await;
                let choices = current_session_definition_choices(txn, Some(PROJECT)).await;
                Ok((resolved, choices))
            })
            .unwrap();
        assert_eq!(found(resolved).identity.name, "fixture-new");
        assert_eq!(choices, Ok(vec!["fixture-new".to_owned()]));
    }

    /// Each name settles on its row before any row is filtered, so an unusable project row hides
    /// a usable global one, and no row fails the list.
    #[test]
    fn choices_settle_each_name_before_filtering() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let names = [
            "fixture-disabled",
            "fixture-invalid",
            "fixture-plain",
            "fixture-retired",
        ];
        for name in names {
            fixture.add(None, name, true, body(json!({})));
        }
        fixture.add(Some(PROJECT), "fixture-disabled", false, body(json!({})));
        fixture.add(
            Some(PROJECT),
            "fixture-invalid",
            true,
            body(json!({"workflows": 5})),
        );
        fixture.add(
            Some(PROJECT),
            "fixture-retired",
            true,
            body(json!({"terminal_backend": "fixture"})),
        );

        assert_eq!(
            fixture.choices(Some(PROJECT)),
            Ok(vec!["fixture-plain".to_owned()])
        );
        for scope in [Some(OTHER), None] {
            assert_eq!(
                fixture.choices(scope),
                Ok(names.map(str::to_owned).to_vec()),
                "{scope:?}"
            );
        }
    }

    /// A choice needs both enabled flags, the persona surface and no pipeline, and the list is in
    /// code-point order.
    #[test]
    fn choices_are_the_activable_names_in_code_point_order() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let with_pipeline = |name: &str| {
            body(json!({"workflows": {
                "rule_selectors": {"include": ["tag:fixture"]},
                "pipeline": name,
            }}))
        };
        fixture.add(None, "row-disabled", false, body(json!({})));
        fixture.add(None, "body-disabled", true, body(json!({"enabled": false})));
        fixture.add(
            None,
            "spawn-only",
            true,
            body(json!({"surfaces": ["spawn"], "prompts": {"agent": "Fixture."}})),
        );
        fixture.add(
            None,
            "with-pipeline",
            true,
            with_pipeline("fixture-pipeline"),
        );
        fixture.add(None, "b", true, with_pipeline(""));
        for name in ["\u{1d49c}", "\u{fb01}", "é", "a", "B"] {
            fixture.add(None, name, true, body(json!({})));
        }

        let expected = ["B", "a", "b", "é", "\u{fb01}", "\u{1d49c}"];
        assert_eq!(
            fixture.choices(None),
            Ok(expected.map(str::to_owned).to_vec())
        );
    }
}
