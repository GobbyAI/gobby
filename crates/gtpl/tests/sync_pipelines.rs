mod common;

mod database {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::Duration;

    use gobby_assets::BUNDLED;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_templates::sync::pipelines::{
        PipelineFile, is_bundled_pipeline_path, sync_bundled_pipelines, sync_embedded_pipelines,
    };
    use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
    use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
    use postgres::Client;
    use postgres::fallible_iterator::FallibleIterator;
    use serde_json::{Value, json};
    use tokio::runtime::{Builder, Runtime};

    const PROJECT_ID: &str = "7f3c0b6e-1d2a-4c55-9e10-00000000c7a1";
    type RowStamps = BTreeMap<(String, Option<String>), (String, String)>;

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
            .expect("start an isolated migrated pipeline database"),
        )
    }

    struct Fixture {
        client: Client,
        pool: Pool,
        runtime: Runtime,
    }

    impl Fixture {
        fn new(db: &RunDatabase) -> Self {
            let mut client = connect_readwrite_without_grant(db.url()).unwrap();
            client
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'pipeline fixture project')",
                    &[&PROJECT_ID],
                )
                .unwrap();
            client
                .batch_execute("LISTEN gobby_definition_revisions")
                .unwrap();
            let pool = Pool::build(
                db.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-pipeline-test".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap();
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            Self {
                client,
                pool,
                runtime,
            }
        }

        fn revision(&mut self) -> i64 {
            self.client
                .query_one(
                    "SELECT COALESCE((SELECT revision FROM definition_revisions WHERE domain = 'pipelines'), 0)",
                    &[],
                )
                .unwrap()
                .get(0)
        }

        fn notifications(&mut self) -> Vec<String> {
            self.client
                .notifications()
                .iter()
                .map(|notice| Ok(notice.payload().to_owned()))
                .collect()
                .unwrap()
        }

        fn seed(&mut self, call: &Value) {
            let mut txn = self.client.transaction().unwrap();
            match text(&call["method"]) {
                "create" => {
                    let args = &call["kwargs"];
                    let project = args["project_id"].as_str().map(|label| {
                        assert_eq!(label, "<project>");
                        PROJECT_ID
                    });
                    txn.execute(
                        "INSERT INTO pipeline_definitions (id, project_id, name, definition_json, source, tags)
                         VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::jsonb, $4, $5::text::jsonb)",
                        &[&project, &text(&args["name"]), &args["definition_json"].to_string(),
                          &text(&args["source"]), &args["tags"].to_string()],
                    ).unwrap();
                }
                "toggle_enabled" => {
                    assert_eq!(txn.execute(
                        "UPDATE pipeline_definitions SET enabled = NOT enabled, enabled_pinned = true,
                             updated_at = clock_timestamp() WHERE name = $1 AND project_id IS NULL",
                        &[&text(&call["row"])],
                    ).unwrap(), 1);
                }
                method => panic!("unhandled pipeline fixture seed {method}"),
            }
            txn.execute(
                "INSERT INTO definition_revisions (domain, revision) VALUES ('pipelines', 1)
                 ON CONFLICT (domain) DO UPDATE SET revision = definition_revisions.revision + 1",
                &[],
            )
            .unwrap();
            txn.commit().unwrap();
        }

        fn sync(&self, files: &BTreeMap<String, Result<String, String>>) -> Value {
            let files: Vec<_> = files
                .iter()
                .map(|(path, contents)| PipelineFile {
                    relative_path: Path::new(path).strip_prefix("shared").unwrap(),
                    contents: contents.as_deref().map_err(String::as_str),
                })
                .collect();
            let report = self
                .runtime
                .block_on(sync_bundled_pipelines(&self.pool, &files));
            json!({"success":true, "synced":report.synced, "updated":report.updated,
                "skipped":report.skipped, "orphaned":report.orphaned, "errors":report.errors})
        }

        fn stamps(&mut self) -> RowStamps {
            self.client.query(
                "SELECT name, project_id::text, id::text, updated_at::text FROM pipeline_definitions",
                &[],
            ).unwrap().into_iter().map(|row| ((row.get(0), row.get(1)), (row.get(2), row.get(3))))
                .collect()
        }

        fn rows(&mut self) -> Vec<Value> {
            self.client.query(
                "SELECT (to_jsonb(p) - 'id' - 'created_at' - 'updated_at' || jsonb_build_object(
                    'project_id', CASE WHEN project_id = $1::text::uuid THEN '<project>' ELSE project_id::text END,
                    'deleted_at', CASE WHEN deleted_at IS NULL THEN NULL ELSE '<ts>' END))::text
                 FROM pipeline_definitions AS p ORDER BY name, project_id",
                &[&PROJECT_ID],
            ).unwrap().into_iter().map(|row| serde_json::from_str(row.get(0)).unwrap()).collect()
        }
    }

    fn text(value: &Value) -> &str {
        value.as_str().expect("oracle string")
    }

    fn write_tree(tree: &mut BTreeMap<String, Result<String, String>>, entries: &Value) {
        for (path, contents) in entries.as_object().unwrap() {
            if contents.is_null() {
                tree.remove(path);
            } else {
                tree.insert(path.clone(), Ok(text(contents).to_owned()));
            }
        }
    }

    fn expected_rows(case: &Value) -> Vec<Value> {
        case["expect"]["result"]["rows"]["pipeline_definitions"]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .map(|mut row| {
                let fields = row.as_object_mut().unwrap();
                fields.remove("id").unwrap();
                for field in ["definition_json", "tags", "canvas_json"] {
                    if let Some(encoded) = fields[field].as_str() {
                        fields.insert(field.to_owned(), serde_json::from_str(encoded).unwrap());
                    }
                }
                row
            })
            .collect()
    }

    fn replay(fixture: &mut Fixture, case: &Value, oracle: &Value) -> Vec<Value> {
        fixture
            .client
            .batch_execute("DELETE FROM pipeline_definitions")
            .unwrap();
        let id = text(&case["id"]);
        let baseline = fixture.revision();
        let mut previous_revision = baseline;
        let mut previous_stamps = fixture.stamps();
        let mut tree = BTreeMap::new();
        let spec = &case["kwargs"];
        write_tree(&mut tree, &spec["tree"]);

        for (index, step) in spec["steps"].as_array().unwrap().iter().enumerate() {
            let expected = &case["expect"]["result"]["steps"][index];
            if step.get("run").is_some() {
                let mut expected = expected["result"].clone();
                for error in expected["errors"].as_array_mut().unwrap() {
                    *error = text(error).replace("<tree>/shared/", "").into();
                }
                assert_eq!(fixture.sync(&tree), expected, "{id} report at step {index}");
            } else if let Some(files) = step.get("files") {
                write_tree(&mut tree, files);
            } else if let Some(paths) = step.get("unreadable") {
                for path in paths.as_array().unwrap() {
                    let path = text(path);
                    let relative = path.strip_prefix("shared/").unwrap();
                    *tree.get_mut(path).unwrap() =
                        Err(format!("[Errno 13] Permission denied: '{relative}'"));
                }
            } else if let Some(call) = step.get("call") {
                fixture.seed(call);
            } else {
                panic!("unhandled pipeline fixture step {step}");
            }

            let revision = fixture.revision();
            assert_eq!(
                revision - baseline,
                oracle["revisions"][id][index].as_i64().unwrap(),
                "{id} revision at step {index}"
            );
            let notifications = if step.get("run").is_some() {
                ((previous_revision + 1)..=revision)
                    .map(|number| format!("pipelines:{number}"))
                    .collect()
            } else {
                Vec::new()
            };
            assert_eq!(
                fixture.notifications(),
                notifications,
                "{id} notifications at step {index}"
            );
            let stamps = fixture.stamps();
            if revision == previous_revision {
                assert_eq!(
                    stamps, previous_stamps,
                    "{id} unexpected write at step {index}"
                );
            }
            for (key, (row_id, _)) in &previous_stamps {
                assert_eq!(&stamps[key].0, row_id, "{id} row identity for {key:?}");
            }
            previous_revision = revision;
            previous_stamps = stamps;
        }
        fixture.rows()
    }

    fn supplemental() -> Value {
        serde_json::from_str(include_str!("fixtures/pipeline_sync_oracle.json")).unwrap()
    }

    #[test]
    fn embedded_pipeline_publication_is_idempotent() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let candidates = BUNDLED
            .under("workflows")
            .filter(|(key, _)| is_bundled_pipeline_path(Path::new(key)))
            .count();
        assert!(candidates > 0);
        let first = fixture
            .runtime
            .block_on(sync_embedded_pipelines(&fixture.pool));
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(first.synced + first.updated + first.skipped, candidates);
        let stamps = fixture.stamps();
        let revision = fixture.revision();

        let second = fixture
            .runtime
            .block_on(sync_embedded_pipelines(&fixture.pool));
        assert!(second.errors.is_empty(), "{:?}", second.errors);
        assert_eq!(second.synced + second.updated + second.orphaned, 0);
        assert_eq!(second.skipped, candidates);
        assert_eq!(fixture.stamps(), stamps);
        assert_eq!(fixture.revision(), revision);
    }

    #[test]
    fn stale_fence_refuses_pipeline_publication_and_orphan_cleanup() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let tree = |name| {
            BTreeMap::from([(
                format!("shared/workflows/pipelines/{name}.yaml"),
                Ok(format!(
                    "name: {name}\ntype: pipeline\nsteps: [{{id: one, exec: 'true'}}]\n"
                )),
            )])
        };
        assert_eq!(fixture.sync(&tree("synth-previous"))["synced"], 1);
        let before = (fixture.rows(), fixture.revision());
        crate::common::bind_stale_fence(&mut fixture.client, &fixture.pool);

        let report = fixture.sync(&tree("synth-replacement"));

        assert_eq!((fixture.rows(), fixture.revision()), before);
        assert!(!report["errors"].as_array().unwrap().is_empty());
    }

    #[test]
    fn bundled_pipeline_cleanup_keeps_project_installed_rows() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        fixture.seed(&json!({"method": "create", "kwargs": {
            "name": "synth-project-orphan",
            "project_id": "<project>",
            "definition_json": {
                "name": "synth-project-orphan", "type": "pipeline",
                "steps": [{"id": "one", "exec": "true"}]
            },
            "source": "installed", "tags": ["gobby"]
        }}));
        let project_row = fixture.rows().pop().unwrap();
        let files = BTreeMap::from([(
            "shared/workflows/pipelines/peer.yaml".to_owned(),
            Ok("name: synth-peer\ntype: pipeline\nsteps: [{id: one, exec: 'true'}]\n".to_owned()),
        )]);
        let revision = fixture.revision();
        let report = fixture.sync(&files);
        assert_eq!(report["synced"], 1);
        assert_eq!(report["orphaned"], 0);
        assert_eq!(fixture.revision() - revision, 1);
        assert_eq!(fixture.rows()[1], project_row);
    }

    #[test]
    fn pipeline_sync_matches_python_scope_and_orphan_restoration() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let oracle = supplemental();
        for case in oracle["cases"].as_array().unwrap() {
            assert_eq!(
                replay(&mut fixture, case, &oracle),
                expected_rows(case),
                "{} stored rows",
                case["id"]
            );
        }
    }

    #[test]
    fn pipeline_sync_matches_python_catalog() {
        let Some(db) = isolated_database() else {
            return;
        };
        let mut fixture = Fixture::new(&db);
        let oracle = supplemental();
        let catalog: Value = serde_json::from_str(include_str!(
            "../../../tests/contracts/catalog/catalog_tpl/sync.json"
        ))
        .unwrap();
        for case in catalog["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|case| text(&case["id"]).starts_with("sync_pipelines_"))
        {
            assert_eq!(
                replay(&mut fixture, case, &oracle),
                expected_rows(case),
                "{} stored rows",
                case["id"]
            );
        }
    }
}
