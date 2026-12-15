//! The enabled definition a name resolves to, read in the caller's transaction behind locks that
//! hold the answer until the transaction ends.

mod database {
    use std::time::Duration;

    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::postgres_pool::{Pool, PoolSettings, Transaction, TransactionError};
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_templates::{
        FencedAgentDefinition, FencedReadError, read_enabled_agent_definition_fenced,
    };
    use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
    use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
    use postgres::Client;
    use serde_json::{Value, json};
    use tokio::runtime::{Builder, Runtime};
    use tokio_postgres::error::SqlState;
    use uuid::Uuid;

    const PROJECT: Uuid = Uuid::from_u128(0x5d1e_93a0_7b4c_4f21_8a6d_0000_0000_f3e1);
    const OTHER: Uuid = Uuid::from_u128(0x5d1e_93a0_7b4c_4f21_8a6d_0000_0000_f3e2);
    const INSERT: &str = "INSERT INTO agent_definitions \
         (id, project_id, name, enabled, definition_json, source) \
         VALUES (gen_random_uuid(), $1::text::uuid, $2, $3, $4::text::jsonb, 'custom') \
         RETURNING id::text";
    const INSERT_STEPS: &str = "INSERT INTO agent_step_workflows \
         (id, agent_definition_id, steps_json, exit_condition) \
         VALUES (gen_random_uuid(), $1::text::uuid, $2::text::jsonb, $3) RETURNING id::text";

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

    type Answer = Result<Option<FencedAgentDefinition>, FencedReadError>;

    struct Fixture {
        client: Client,
        pool: Pool,
        runtime: Runtime,
        url: String,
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
                    application_name: "gobby-gdaemon-fenced-test".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap();
            Self {
                client,
                pool,
                runtime: Builder::new_current_thread().enable_all().build().unwrap(),
                url: db.url().to_owned(),
            }
        }

        fn add(&mut self, project: Option<Uuid>, name: &str, enabled: bool, body: Value) -> String {
            let project = project.map(|id| id.to_string());
            self.client
                .query_one(INSERT, &[&project, &name, &enabled, &body.to_string()])
                .unwrap()
                .get(0)
        }

        /// A second session with an open transaction, for the writes the read must not pass.
        fn writer(&self) -> Client {
            let mut writer = connect_readwrite_without_grant(&self.url).unwrap();
            writer.batch_execute("BEGIN").unwrap();
            writer
        }

        /// The caller's own answer, with `then` run in the same transaction after it. The pool
        /// reports a transaction with a failed statement as aborted, so both are taken before the
        /// transaction ends.
        fn read_then<T>(
            &self,
            name: &str,
            project: Option<Uuid>,
            then: impl AsyncFnOnce(&Transaction<'_>, &Answer) -> T,
        ) -> (Answer, T) {
            let mut answer = None;
            let ended = self.runtime.block_on(async {
                self.pool
                    .transaction(None, async |txn| {
                        let read = read_enabled_agent_definition_fenced(txn, name, project).await;
                        let after = then(txn, &read).await;
                        answer = Some((read, after));
                        Ok::<_, TransactionError>(())
                    })
                    .await
            });
            answer.unwrap_or_else(|| panic!("the read did not run: {ended:?}"))
        }

        fn read(&self, name: &str, project: Option<Uuid>) -> Answer {
            self.read_then(name, project, async |_, _| ()).0
        }
    }

    fn found(answer: Answer) -> FencedAgentDefinition {
        match answer {
            Ok(Some(found)) => found,
            other => panic!("expected a definition: {other:?}"),
        }
    }

    fn busy(answer: Answer) {
        assert!(matches!(answer, Err(FencedReadError::Busy)), "{answer:?}");
    }

    /// A project's enabled row answers ahead of the global one, with its identity, its validated
    /// body under the row's name and its step workflow read back into the stored body.
    #[test]
    fn an_enabled_row_answers_with_its_identity_and_hydrated_body() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let global = fixture.add(None, "fixture-both", true, body(json!({})));
        let project = fixture.add(
            Some(PROJECT),
            "fixture-both",
            true,
            body(json!({"name": "stored-name", "provider": "inherit"})),
        );
        let steps = json!([{"name": "begin"}]);
        let child: String = fixture
            .client
            .query_one(
                INSERT_STEPS,
                &[&project, &steps.to_string(), &"current_step == 'begin'"],
            )
            .unwrap()
            .get(0);

        let answer = found(fixture.read("fixture-both", Some(PROJECT)));
        assert_eq!(answer.identity.id, project);
        assert_eq!(answer.identity.name, "fixture-both");
        assert_eq!(answer.identity.project_id, Some(PROJECT.to_string()));
        assert_eq!(answer.identity.step_workflow_id, Some(child));
        let validated = answer.body.normalized();
        assert_eq!(validated["name"], "fixture-both");
        assert_eq!(validated["provider"], "inherit");
        assert_eq!(answer.hydrated["name"], "stored-name");
        assert_eq!(
            answer.hydrated["step_workflow"]["steps"][0]["name"],
            "begin"
        );
        assert_eq!(
            answer.hydrated["step_workflow"]["exit_condition"],
            "current_step == 'begin'"
        );

        for scope in [Some(OTHER), None] {
            let answer = found(fixture.read("fixture-both", scope));
            assert_eq!(answer.identity.id, global, "{scope:?}");
            assert_eq!(answer.identity.step_workflow_id, None, "{scope:?}");
            assert!(!answer.hydrated.contains_key("step_workflow"), "{scope:?}");
        }
    }

    /// No row, a deleted row and a disabled row all answer None, and a disabled project row
    /// still shadows the enabled global one.
    #[test]
    fn a_missing_or_disabled_row_answers_none() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        fixture.add(None, "fixture-shadowed", true, body(json!({})));
        fixture.add(Some(PROJECT), "fixture-shadowed", false, body(json!({})));
        fixture.add(None, "fixture-disabled", false, body(json!({})));
        let deleted = fixture.add(None, "fixture-deleted", true, body(json!({})));
        fixture
            .client
            .execute(
                "UPDATE agent_definitions SET deleted_at = now() WHERE id = $1::text::uuid",
                &[&deleted],
            )
            .unwrap();

        for (name, scope) in [
            ("fixture-absent", Some(PROJECT)),
            ("fixture-shadowed", Some(PROJECT)),
            ("fixture-disabled", None),
            ("fixture-deleted", None),
        ] {
            let answer = fixture.read(name, scope);
            assert!(matches!(answer, Ok(None)), "{name}: {answer:?}");
        }
        assert!(
            fixture
                .read("fixture-shadowed", None)
                .is_ok_and(|a| a.is_some())
        );
    }

    /// An enabled row whose body does not validate is its own error.
    #[test]
    fn an_invalid_body_is_its_own_error() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        fixture.add(None, "fixture-invalid", true, body(json!({"workflows": 5})));

        let answer = fixture.read("fixture-invalid", None);
        assert!(
            matches!(answer, Err(FencedReadError::Invalid)),
            "{answer:?}"
        );
    }

    /// An open write to any definition row, even one the name does not resolve to, answers Busy
    /// at once, and the read answers again once that write ends.
    #[test]
    fn an_open_write_to_any_definition_answers_busy() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        fixture.add(None, "fixture-read", true, body(json!({})));
        let unrelated = fixture.add(None, "fixture-unrelated", true, body(json!({})));

        let mut writer = fixture.writer();
        writer
            .execute(
                "UPDATE agent_definitions SET description = 'edited' WHERE id = $1::text::uuid",
                &[&unrelated],
            )
            .unwrap();
        busy(fixture.read("fixture-read", None));
        writer.batch_execute("ROLLBACK").unwrap();

        found(fixture.read("fixture-read", None));
    }

    /// An open insert of a project row that would shadow the global answer answers Busy.
    #[test]
    fn an_open_project_shadow_insert_answers_busy() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let global = fixture.add(None, "fixture-shadow", true, body(json!({})));

        let mut writer = fixture.writer();
        let project = Some(PROJECT.to_string());
        writer
            .query_one(
                INSERT,
                &[
                    &project,
                    &"fixture-shadow",
                    &true,
                    &body(json!({})).to_string(),
                ],
            )
            .unwrap();
        busy(fixture.read("fixture-shadow", Some(PROJECT)));
        writer.batch_execute("ROLLBACK").unwrap();

        assert_eq!(
            found(fixture.read("fixture-shadow", Some(PROJECT)))
                .identity
                .id,
            global
        );
    }

    /// An open insert of the first step workflow of the answering row answers Busy.
    #[test]
    fn an_open_step_workflow_insert_answers_busy() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let parent = fixture.add(None, "fixture-steps", true, body(json!({})));

        let mut writer = fixture.writer();
        writer
            .query_one(
                INSERT_STEPS,
                &[
                    &parent,
                    &json!([{"name": "begin"}]).to_string(),
                    &None::<String>,
                ],
            )
            .unwrap();
        busy(fixture.read("fixture-steps", None));
        writer.batch_execute("ROLLBACK").unwrap();

        assert_eq!(
            found(fixture.read("fixture-steps", None))
                .identity
                .step_workflow_id,
            None
        );
    }

    /// An editor holding the answering row FOR UPDATE, before it writes, answers Busy.
    #[test]
    fn an_editor_holding_the_row_answers_busy() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let row = fixture.add(None, "fixture-held", true, body(json!({})));

        let mut writer = fixture.writer();
        writer
            .query_one(
                "SELECT id FROM agent_definitions WHERE id = $1::text::uuid FOR UPDATE",
                &[&row],
            )
            .unwrap();
        busy(fixture.read("fixture-held", None));
        writer.batch_execute("ROLLBACK").unwrap();

        found(fixture.read("fixture-held", None));
    }

    /// After an answer, no session can write either table until the caller's transaction ends.
    #[test]
    fn an_answer_holds_both_tables_until_the_transaction_ends() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let row = fixture.add(None, "fixture-hold", true, body(json!({})));
        let other = &fixture.pool;
        let steps = json!([{"name": "begin"}]).to_string();

        let (answer, refused) = fixture.read_then("fixture-hold", None, async |_, _| {
            let client = other.get().await.expect("a second pooled session");
            let mut refused = Vec::new();
            for (statement, params) in [
                (
                    "UPDATE agent_definitions SET description = 'edited' \
                     WHERE id = $1::text::uuid",
                    vec![row.clone()],
                ),
                (
                    "INSERT INTO agent_step_workflows (id, agent_definition_id, steps_json) \
                     VALUES (gen_random_uuid(), $1::text::uuid, $2::text::jsonb)",
                    vec![row.clone(), steps.clone()],
                ),
            ] {
                client
                    .batch_execute("BEGIN; SET LOCAL lock_timeout = '200ms'")
                    .await
                    .unwrap();
                let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
                    .iter()
                    .map(|param| param as &(dyn tokio_postgres::types::ToSql + Sync))
                    .collect();
                let error = client.execute(statement, &params).await.err();
                refused.push(error.and_then(|error| error.code().cloned()));
                client.batch_execute("ROLLBACK").await.unwrap();
            }
            refused
        });
        found(answer);
        assert_eq!(
            refused,
            vec![
                Some(SqlState::LOCK_NOT_AVAILABLE),
                Some(SqlState::LOCK_NOT_AVAILABLE)
            ]
        );
    }

    /// The caller's own uncommitted writes to both tables neither block its read nor hide from it.
    #[test]
    fn the_callers_own_writes_answer() {
        let Some(db) = isolated_database() else {
            return;
        };
        let fixture = Fixture::new(&db);
        let written = body(json!({})).to_string();
        let project = PROJECT.to_string();
        let mut answer = None;
        fixture.runtime.block_on(async {
            fixture
                .pool
                .transaction(None, async |txn| {
                    let id: String = txn
                        .query_one(INSERT, &[&project, &"fixture-own", &true, &written])
                        .await
                        .expect("the insert runs")
                        .get(0);
                    let steps = json!([{"name": "begin"}]).to_string();
                    txn.query_one(INSERT_STEPS, &[&id, &steps, &"current_step == 'begin'"])
                        .await
                        .expect("the child insert runs");
                    answer = Some(
                        read_enabled_agent_definition_fenced(txn, "fixture-own", Some(PROJECT))
                            .await,
                    );
                    Ok::<_, TransactionError>(())
                })
                .await
                .unwrap();
        });
        let answer = found(answer.unwrap());
        assert_eq!(answer.identity.name, "fixture-own");
        assert!(answer.identity.step_workflow_id.is_some());
    }

    /// A transaction whose snapshot could predate the locks fails closed: only READ COMMITTED,
    /// which takes a fresh snapshot for each statement, can read what the locks hold.
    #[test]
    fn a_transaction_not_in_read_committed_fails() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        fixture.add(None, "fixture-isolated", true, body(json!({})));
        for level in ["REPEATABLE READ", "SERIALIZABLE"] {
            let local = format!("SET TRANSACTION ISOLATION LEVEL {level}");
            let mut answer = None;
            let ended = fixture.runtime.block_on(async {
                fixture
                    .pool
                    .transaction_with_local(Some(&local), None, async |txn| {
                        txn.query_one("SELECT 1", &[])
                            .await
                            .expect("the snapshot is taken");
                        answer = Some(
                            read_enabled_agent_definition_fenced(txn, "fixture-isolated", None)
                                .await,
                        );
                        Ok::<_, TransactionError>(())
                    })
                    .await
            });
            let answer = answer.unwrap_or_else(|| panic!("{level}: did not run: {ended:?}"));
            assert!(
                matches!(answer, Err(FencedReadError::Failed)),
                "{level}: {answer:?}"
            );
        }
        found(fixture.read("fixture-isolated", None));
    }
}
