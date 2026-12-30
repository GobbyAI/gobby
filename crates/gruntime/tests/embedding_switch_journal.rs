use std::{path::Path, process::Command, sync::Arc, time::Duration};

use gobby_core::{
    config::EmbeddingConfig,
    embedding_generation::{
        CapturedEmbeddingConfig, CollectionNameResolver, EmbeddingGenerationError,
        EmbeddingGenerationSnapshot, EmbeddingGenerationState, ProjectionSourceKind, SwitchJournal,
        SwitchPhase, serving_binding,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::SchemaRunner,
};
use gobby_runtime::{
    config::active_state,
    config_publication,
    embedding_switch::{EmbeddingSwitchError as Error, EmbeddingSwitchJournal},
    secrets::SecretStore,
};
use gobby_test_support::{
    database::start_run_database,
    hub_guard::{check_test_hub, database_url_for_tests},
};
use postgres::fallible_iterator::FallibleIterator;
use serde_json::{Value, json};

const JOURNAL_KEY: &str = "ai.embeddings.switch_run";
const PROOF_KEY: &str = "ai.embeddings.completed_switch";
const RUN_ID: &str = "1024-cafe4080";

const PYTHON_JOURNAL: &str = r#"
import json
import os
import sys

from gobby.config.embedding_keys import EMBEDDING_SWITCH_JOURNAL_KEY
from gobby.storage.config_mutations import ConfigPatch, EmbeddingConfigMutationBlocked
from gobby.storage.config_store import ConfigStore
from gobby.storage.hub.postgres import PostgresHubDatabase

db = PostgresHubDatabase(os.environ['DATABASE_URL'])
try:
    store = ConfigStore(db)
    operation, value = sys.argv[1], json.loads(sys.argv[2])
    if operation == 'seed':
        store.set_internal_lifecycle(EMBEDDING_SWITCH_JOURNAL_KEY, value)
        result = store.get_internal_lifecycle(EMBEDDING_SWITCH_JOURNAL_KEY)
    elif operation == 'read':
        from gobby.ai.embedding_switch import get_switch_status

        journal = get_switch_status(store)
        result = journal.to_dict() if journal is not None else None
    elif operation == 'complete':
        from gobby.ai.embedding_switch import complete_switch, get_switch_status

        journal = get_switch_status(store)
        assert journal is not None
        result = complete_switch(store, journal).committed_revision
    elif operation == 'structural_patch':
        try:
            store.patch(expected_revision=value, patch=ConfigPatch(values={
                'ai.embeddings.model': 'fixture-model-change',
            }))
        except EmbeddingConfigMutationBlocked:
            result = 'blocked'
        else:
            result = 'accepted'
    else:
        raise ValueError(operation)
    print(json.dumps(result))
finally:
    db.close()
"#;

fn python_journal(dsn: &str, operation: &str, input: &Value) -> Value {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let home = tempfile::tempdir().expect("isolated Python state");
    let result = Command::new("uv")
        .args([
            "run",
            "--no-sync",
            "python",
            "-c",
            PYTHON_JOURNAL,
            operation,
        ])
        .arg(input.to_string())
        .current_dir(&repository)
        .env("PYTHONPATH", repository.join("src"))
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_TEST_PROTECT", "1")
        .env("DATABASE_URL", dsn)
        .output()
        .expect("run the isolated Python journal oracle");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).expect("decode the Python journal response")
}

fn with_journal(
    test: impl FnOnce(
        &str,
        &Arc<Pool>,
        &EmbeddingGenerationState,
        &EmbeddingSwitchJournal<'_>,
        &tokio::runtime::Runtime,
    ),
) {
    let url = database_url_for_tests().unwrap_or_else(|error| panic!("{error}"));
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = start_run_database(&guard).expect("create an isolated run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to the run");
    SchemaRunner::new(&mut client, "public")
        .and_then(|runner| {
            runner
                .with_catalog_lock_wait(
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                )
                .apply()
        })
        .expect("apply the schema");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-test-embedding-switch-journal".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )
        .unwrap(),
    );
    let state = EmbeddingGenerationState::new(Arc::clone(&pool));
    let home = tempfile::tempdir().expect("isolated secret store home");
    let secrets = SecretStore::new(Arc::clone(&pool), home.path().to_path_buf());
    let writer = EmbeddingSwitchJournal::new(&pool, &secrets);
    test(run.url(), &pool, &state, &writer, &runtime);
}

fn legacy_journal(phase: &str) -> Value {
    json!({
        "run_id": RUN_ID,
        "catalog_key": "qwen3-0.6b-q8",
        "target_dim": 1024,
        "target_model": "qwen3-embedding:0.6b-q8_0",
        "target_query_prefix": "Instruct: Given a search query, retrieve relevant passages that answer the query\nQuery: ",
        "target_api_base": "http://127.0.0.1:11434/v1",
        "provider": "ollama",
        "phase": phase,
        "started_at": "2026-01-01T00:00:00+00:00",
        "updated_at": "2026-01-01T00:00:00+00:00"
    })
}

#[test]
fn new_run_cannot_take_over_an_aborted_journal_until_cleanup_removes_it() {
    // F2 ruling 31ce06a9: Python's ConfigStore refuses any different run id until
    // cleanup deletes the aborted journal, so a new run must not orphan its staged names.
    with_journal(|_, pool, _, writer, runtime| {
        runtime.block_on(async {
            let previous: SwitchJournal =
                serde_json::from_value(legacy_journal("aborted")).unwrap();
            let mut replacement: SwitchJournal =
                serde_json::from_value(legacy_journal("staging")).unwrap();
            replacement.run_id = "1024-cafe4081".into();
            let before = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
            let observed = writer
                .compare_and_set_switch_journal(before.revision, None, Some(&previous))
                .await
                .unwrap();

            for expected_run in [None, Some(previous.run_id.as_str())] {
                assert!(
                    matches!(
                        writer
                            .compare_and_set_switch_journal(
                                observed,
                                expected_run,
                                Some(&replacement)
                            )
                            .await,
                        Err(Error::SwitchJournalConflict)
                    ),
                    "must refuse a new run over an aborted run before its cleanup \
                     (expected owner {expected_run:?})"
                );
            }
            let after = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
            assert_eq!(after.revision, observed);
            assert_eq!(
                row(&after, JOURNAL_KEY).value,
                serde_json::to_value(&previous).unwrap()
            );

            let cleared = writer
                .compare_and_set_switch_journal(observed, Some(&previous.run_id), None)
                .await
                .unwrap();
            let written = writer
                .compare_and_set_switch_journal(cleared, None, Some(&replacement))
                .await
                .expect("a new run starts once cleanup removed the aborted journal");
            let after = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
            assert_eq!(after.revision, written);
            assert_eq!(
                row(&after, JOURNAL_KEY).value,
                serde_json::to_value(replacement).unwrap()
            );
        });
    });
}

#[test]
fn new_run_cannot_take_over_any_existing_journal_without_writes() {
    with_journal(|_, pool, _, writer, runtime| {
        runtime.block_on(async {
            let mut replacement: SwitchJournal =
                serde_json::from_value(legacy_journal("staging")).unwrap();
            replacement.run_id = "1024-cafe4081".into();
            let mut revision = EmbeddingGenerationSnapshot::read(pool)
                .await
                .unwrap()
                .revision;
            for phase in ["staging", "building", "flipping", "active", "gc", "aborted"] {
                let previous: SwitchJournal =
                    serde_json::from_value(legacy_journal(phase)).unwrap();
                let observed = writer
                    .compare_and_set_switch_journal(revision, None, Some(&previous))
                    .await
                    .unwrap();
                for expected_run in [None, Some(previous.run_id.as_str())] {
                    assert!(
                        matches!(
                            writer
                                .compare_and_set_switch_journal(
                                    observed,
                                    expected_run,
                                    Some(&replacement)
                                )
                                .await,
                            Err(Error::SwitchJournalConflict)
                        ),
                        "must refuse a new run over a {phase} run (expected owner {expected_run:?})"
                    );
                }
                let after = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
                assert_eq!(after.revision, observed);
                assert_eq!(
                    row(&after, JOURNAL_KEY).value,
                    serde_json::to_value(&previous).unwrap()
                );
                revision = writer
                    .compare_and_set_switch_journal(observed, Some(&previous.run_id), None)
                    .await
                    .unwrap();
            }
        });
    });
}

#[test]
fn concurrent_starts_refuse_aborted_and_allow_one_winner_after_cleanup() {
    with_journal(|_, pool, _, writer, runtime| {
        runtime.block_on(async {
            let previous: SwitchJournal =
                serde_json::from_value(legacy_journal("aborted")).unwrap();
            let mut first: SwitchJournal =
                serde_json::from_value(legacy_journal("staging")).unwrap();
            first.run_id = "1024-cafe4081".into();
            let mut second = first.clone();
            second.run_id = "1024-cafe4082".into();
            let base = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
            let observed = writer
                .compare_and_set_switch_journal(base.revision, None, Some(&previous))
                .await
                .unwrap();

            let (first_result, second_result) = tokio::join!(
                writer.compare_and_set_switch_journal(observed, None, Some(&first)),
                writer.compare_and_set_switch_journal(observed, None, Some(&second)),
            );
            assert!(
                matches!(
                    (first_result, second_result),
                    (
                        Err(Error::SwitchJournalConflict),
                        Err(Error::SwitchJournalConflict)
                    )
                ),
                "neither run may replace an aborted journal before its cleanup"
            );
            let unchanged = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
            assert_eq!(unchanged.revision, observed);
            assert_eq!(
                row(&unchanged, JOURNAL_KEY).value,
                serde_json::to_value(&previous).unwrap()
            );

            let cleared = writer
                .compare_and_set_switch_journal(observed, Some(&previous.run_id), None)
                .await
                .unwrap();
            let (first_result, second_result) = tokio::join!(
                writer.compare_and_set_switch_journal(cleared, None, Some(&first)),
                writer.compare_and_set_switch_journal(cleared, None, Some(&second)),
            );
            let (revision, winner) = match (first_result, second_result) {
                (Ok(revision), Err(Error::SwitchJournalConflict)) => (revision, first),
                (Err(Error::SwitchJournalConflict), Ok(revision)) => (revision, second),
                (a, b) => panic!("expected one replacement winner and one conflict: {a:?}, {b:?}"),
            };
            let after = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
            assert_eq!(after.revision, revision);
            assert_eq!(
                row(&after, JOURNAL_KEY).value,
                serde_json::to_value(winner).unwrap()
            );
        });
    });
}

fn flipping_journal() -> Value {
    let mut journal = legacy_journal("flipping");
    journal["physical_names"] = json!({
        "memories": format!("memories@{RUN_ID}"),
        "tool_embeddings": format!("tool_embeddings@{RUN_ID}")
    });
    journal["caught_up_watermark"] = json!(15);
    journal
}

fn row<'a>(
    snapshot: &'a EmbeddingGenerationSnapshot,
    key: &str,
) -> &'a gobby_core::embedding_generation::EmbeddingConfigRow {
    snapshot.rows.iter().find(|row| row.key == key).expect(key)
}

fn pending_config_notifications(client: &mut postgres::Client) -> Vec<String> {
    client.simple_query("SELECT 1").expect("pump notifications");
    let mut notifications = client.notifications();
    let mut pending = notifications.iter();
    let mut payloads = Vec::new();
    while let Some(notification) = pending.next().expect("read notifications") {
        payloads.push(notification.payload().to_owned());
    }
    payloads
}

fn assert_restricted_lifecycle_row(client: &mut postgres::Client, key: &str) {
    let row = client
        .query_one("SELECT is_secret FROM config_store WHERE key = $1", &[&key])
        .expect("read the lifecycle row's secrecy classification");
    assert!(row.get::<_, bool>(0), "{key} must be marked restricted");
}

#[test]
fn journal_interoperates_with_python() {
    with_journal(|dsn, pool, _state, writer, runtime| {
        let stored = python_journal(dsn, "seed", &legacy_journal("staging"));
        let before = runtime
            .block_on(EmbeddingGenerationSnapshot::read(pool))
            .unwrap();
        let mut journal: SwitchJournal = serde_json::from_value(stored).unwrap();
        assert_eq!(journal.run_id, RUN_ID);
        assert!(journal.old_catalog_id.is_none());
        assert!(journal.old_physical_names.is_empty());
        assert!(journal.physical_names.is_empty());
        assert_eq!(journal.caught_up_watermark, 0);
        journal.phase = SwitchPhase::Building;
        journal.old_dim = Some(768);
        journal
            .physical_names
            .insert("memories".into(), format!("memories@{RUN_ID}"));
        let mut listener = connect_readwrite_without_grant(dsn).unwrap();
        listener
            .batch_execute("LISTEN gobby_config_changed")
            .unwrap();

        let revision = runtime
            .block_on(writer.compare_and_set_switch_journal(
                before.revision,
                Some(RUN_ID),
                Some(&journal),
            ))
            .expect("valid same-run CAS");
        assert_eq!(revision, before.revision + 1);
        assert_restricted_lifecycle_row(&mut listener, JOURNAL_KEY);
        assert_eq!(
            pending_config_notifications(&mut listener),
            [revision.to_string()]
        );
        assert_eq!(
            python_journal(dsn, "read", &Value::Null),
            serde_json::to_value(&journal).unwrap()
        );
        assert_eq!(
            python_journal(dsn, "structural_patch", &json!(revision)),
            "blocked"
        );
        for (expected_revision, expected_run) in [
            (before.revision, Some(RUN_ID)),
            (revision, Some("other-run")),
            (revision, None),
        ] {
            assert!(matches!(
                runtime.block_on(writer.compare_and_set_switch_journal(
                    expected_revision,
                    expected_run,
                    None
                )),
                Err(Error::SwitchJournalConflict)
            ));
        }
        assert_eq!(
            runtime
                .block_on(writer.compare_and_set_switch_journal(
                    revision,
                    Some(RUN_ID),
                    Some(&journal)
                ))
                .unwrap(),
            revision
        );
        assert!(pending_config_notifications(&mut listener).is_empty());
        journal.phase = SwitchPhase::Aborted;
        let aborted = runtime
            .block_on(writer.compare_and_set_switch_journal(revision, Some(RUN_ID), Some(&journal)))
            .unwrap();
        assert_eq!(
            python_journal(dsn, "read", &Value::Null)["phase"],
            "aborted"
        );
        assert!(matches!(
            runtime.block_on(writer.compare_and_set_switch_journal(aborted, None, Some(&journal))),
            Err(Error::SwitchJournalConflict)
        ));
        let cleared = runtime
            .block_on(writer.compare_and_set_switch_journal(aborted, Some(RUN_ID), None))
            .unwrap();
        assert!(python_journal(dsn, "read", &Value::Null).is_null());

        journal.phase = SwitchPhase::Staging;
        let mut malformed = journal.clone();
        malformed.run_id = "unknown".into();
        assert!(matches!(
            runtime.block_on(writer.compare_and_set_switch_journal(
                cleared,
                None,
                Some(&malformed)
            )),
            Err(Error::Generation(
                EmbeddingGenerationError::InvalidSwitchJournal
            ))
        ));
        let started = runtime
            .block_on(writer.compare_and_set_switch_journal(cleared, None, Some(&journal)))
            .expect("start a native switch when there is no owner");
        assert_eq!(started, cleared + 1);
        let mut competing = journal.clone();
        competing.run_id = "1024-other".into();
        assert!(matches!(
            runtime.block_on(writer.compare_and_set_switch_journal(
                started,
                None,
                Some(&competing)
            )),
            Err(Error::SwitchJournalConflict)
        ));
        assert_eq!(python_journal(dsn, "read", &Value::Null)["run_id"], RUN_ID);
    });
}

#[test]
fn native_reader_uses_only_the_python_restricted_lifecycle_rows() {
    with_journal(|dsn, pool, state, _writer, runtime| {
        let stored = python_journal(dsn, "seed", &flipping_journal());
        let journal: SwitchJournal = serde_json::from_value(stored).unwrap();
        let mut admin = connect_readwrite_without_grant(dsn).unwrap();
        admin
            .execute(
                "INSERT INTO config_store (key, value, revision, is_secret)
                 VALUES ('ai.embeddings.model', '\"fixture-restricted\"', 0, true),
                        ('ai.embeddings.dim', '768', 0, false)",
                &[],
            )
            .unwrap();

        let staged = runtime
            .block_on(EmbeddingGenerationSnapshot::read(pool))
            .unwrap();
        assert!(
            !staged
                .rows
                .iter()
                .any(|row| row.key == "ai.embeddings.model")
        );
        let staged_journal_visible = staged.rows.iter().any(|row| row.key == JOURNAL_KEY);
        let physical = format!("memories@{RUN_ID}");
        let staged_target_visible = runtime
            .block_on(state.projection_targets(ProjectionSourceKind::Memory, "memories"))
            .unwrap()
            .iter()
            .any(|target| target == &physical);

        let completed_revision = python_journal(dsn, "complete", &Value::Null)
            .as_i64()
            .expect("Python completion revision");
        let completed = runtime
            .block_on(EmbeddingGenerationSnapshot::read(pool))
            .unwrap();
        let completed_proof_visible = completed.rows.iter().any(|row| row.key == PROOF_KEY);
        let captured = CapturedEmbeddingConfig {
            config: EmbeddingConfig {
                api_base: journal.target_api_base.unwrap(),
                model: journal.target_model,
                api_key: None,
                query_prefix: journal.target_query_prefix,
                timeout_seconds: 10,
            },
            revision: completed_revision,
            dim: journal.target_dim,
        };
        let binding_uses_physical = serving_binding(&completed, captured, 0).is_ok_and(|binding| {
            binding
                .collection(ProjectionSourceKind::Memory, "memories")
                .is_ok_and(|name| name == physical)
        });

        assert_eq!(
            (
                staged_journal_visible,
                staged_target_visible,
                completed_proof_visible,
                binding_uses_physical
            ),
            (true, true, true, true),
            "Python lifecycle journal, staged projection target, completion proof and physical serving collection must all be visible"
        );
    });
}

#[test]
fn completion_commits_five_keys_proof_and_gc_obligation_together() {
    with_journal(|dsn, pool, state, writer, runtime| {
        let mut admin = connect_readwrite_without_grant(dsn).unwrap();
        admin
            .batch_execute(
                "INSERT INTO config_store (key, value, revision) VALUES
                 ('ai.embeddings.model', '\"nomic-embed-text\"', 0),
                 ('ai.embeddings.dim', '768', 0);",
            )
            .expect("seed overrides that differ from the completing model and dimension");
        let stored = python_journal(dsn, "seed", &flipping_journal());
        let before = runtime
            .block_on(EmbeddingGenerationSnapshot::read(pool))
            .unwrap();
        let journal: SwitchJournal = serde_json::from_value(stored).unwrap();
        let mut listener = connect_readwrite_without_grant(dsn).unwrap();
        listener
            .batch_execute("LISTEN gobby_config_changed")
            .unwrap();
        admin
            .batch_execute(
                r#"
            CREATE FUNCTION fixture_reject_completion() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF NEW.key = 'ai.embeddings.completed_switch' THEN
                    RAISE EXCEPTION 'fixture rejected completion';
                END IF;
                RETURN NEW;
            END $$;
            CREATE TRIGGER fixture_reject_completion BEFORE INSERT OR UPDATE ON config_store
            FOR EACH ROW EXECUTE FUNCTION fixture_reject_completion();
        "#,
            )
            .unwrap();
        assert!(
            runtime
                .block_on(writer.complete_embedding_switch(before.revision, &journal))
                .is_err()
        );
        let after_failure = runtime
            .block_on(EmbeddingGenerationSnapshot::read(pool))
            .unwrap();
        assert_eq!(after_failure.revision, before.revision);
        assert!(
            after_failure
                .rows
                .iter()
                .map(|row| (&row.key, &row.value, row.revision))
                .eq(before
                    .rows
                    .iter()
                    .map(|row| (&row.key, &row.value, row.revision))),
            "failed completion must preserve every config row and revision"
        );
        assert!(pending_config_notifications(&mut listener).is_empty());
        admin
            .batch_execute("DROP TRIGGER fixture_reject_completion ON config_store")
            .unwrap();

        let proof = runtime
            .block_on(writer.complete_embedding_switch(before.revision, &journal))
            .expect("valid completion");
        assert_restricted_lifecycle_row(&mut admin, JOURNAL_KEY);
        assert_restricted_lifecycle_row(&mut admin, PROOF_KEY);
        let after = runtime
            .block_on(EmbeddingGenerationSnapshot::read(pool))
            .unwrap();
        assert_eq!(after.revision, before.revision + 1);
        assert_eq!(proof.committed_revision, after.revision);
        for (key, expected) in [
            ("ai.embeddings.model", json!(journal.target_model)),
            ("ai.embeddings.dim", json!(journal.target_dim)),
            ("ai.embeddings.catalog_key", json!(journal.catalog_key)),
            (
                "ai.embeddings.query_prefix",
                json!(journal.target_query_prefix),
            ),
            ("ai.embeddings.api_base", json!(journal.target_api_base)),
        ] {
            assert_eq!(row(&after, key).value, expected, "{key}");
        }
        assert_eq!(
            row(&after, PROOF_KEY).value,
            serde_json::to_value(&proof).unwrap()
        );
        assert_eq!(row(&after, JOURNAL_KEY).value["phase"], "gc");
        assert_eq!(
            pending_config_notifications(&mut listener),
            [after.revision.to_string()]
        );
        assert_eq!(python_journal(dsn, "read", &Value::Null)["phase"], "gc");
        assert_eq!(
            python_journal(dsn, "structural_patch", &json!(after.revision)),
            "blocked"
        );
        assert!(matches!(
            runtime.block_on(writer.compare_and_set_switch_journal(
                after.revision,
                None,
                Some(&journal)
            )),
            Err(Error::SwitchJournalConflict)
        ));
        let captured = CapturedEmbeddingConfig {
            config: EmbeddingConfig {
                api_base: journal.target_api_base.clone().unwrap(),
                model: journal.target_model.clone(),
                api_key: None,
                query_prefix: journal.target_query_prefix.clone(),
                timeout_seconds: 10,
            },
            revision: after.revision,
            dim: journal.target_dim,
        };
        let binding = serving_binding(&after, captured, 0).expect("the committed proof verifies");
        assert_eq!(binding.generation, RUN_ID);
        assert_eq!(binding.caught_up_watermark, 15);
        let home = tempfile::tempdir().unwrap();
        let secrets = SecretStore::new(Arc::clone(pool), home.path().to_owned());
        let token = gobby_core::grant::deployment_token(home.path());
        runtime.block_on(async {
            let active = config_publication::prepare(pool, &secrets, &token, None)
                .await
                .expect("prepare publication from the verified completion")
                .expect("boot prepares an active document");
            assert!(
                config_publication::publish(pool, &token, &active)
                    .await
                    .unwrap()
            );
            let published = active_state(pool, &token).await.unwrap().unwrap();
            assert_eq!(published.revision, proof.committed_revision);
            assert_eq!(
                published.document.active_values[PROOF_KEY]["run_id"],
                RUN_ID
            );
            assert_eq!(
                published.document.active_values["ai.embeddings.model"],
                proof.target_model
            );
        });
        assert_eq!(
            runtime
                .block_on(state.projection_targets(ProjectionSourceKind::Memory, "memories"))
                .unwrap(),
            ["memories".to_owned(), format!("memories@{RUN_ID}")]
        );
        runtime
            .block_on(writer.compare_and_set_switch_journal(after.revision, Some(RUN_ID), None))
            .unwrap();
        assert!(python_journal(dsn, "read", &Value::Null).is_null());
    });
}

#[test]
fn collection_names_match_python() {
    let names = CollectionNameResolver::for_run(RUN_ID).expect("resolve managed names");
    assert_eq!(
        names.active_aliases[&ProjectionSourceKind::Memory],
        "memories"
    );
    assert_eq!(
        names.active_aliases[&ProjectionSourceKind::Tool],
        "tool_embeddings"
    );
    assert_eq!(
        names.physical_names[&ProjectionSourceKind::Memory],
        "memories@1024-cafe4080"
    );
    assert_eq!(
        names.physical_names[&ProjectionSourceKind::Tool],
        "tool_embeddings@1024-cafe4080"
    );
    assert_eq!(
        CollectionNameResolver::retired_kinds(),
        ["gobby_github_issues"]
    );
}
