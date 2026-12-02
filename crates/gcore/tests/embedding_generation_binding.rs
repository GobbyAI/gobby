#![cfg(feature = "postgres-pool")]

use std::time::Duration;

use gobby_core::{
    config::EmbeddingConfig,
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingConfigRow, EmbeddingGenerationError,
        EmbeddingGenerationSnapshot, ProjectionSourceKind, managed_projection_targets,
        serving_binding,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::SchemaRunner,
};
use gobby_test_support::{
    database::start_run_database,
    hub_guard::{DbUrlError, check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};

const COMPLETED: &str = "ai.embeddings.completed_switch";
const JOURNAL: &str = "ai.embeddings.switch_run";
const MODEL: &str = "ai.embeddings.model";
const DIM: &str = "ai.embeddings.dim";

fn row(key: &str, value: Value, revision: i64) -> EmbeddingConfigRow {
    EmbeddingConfigRow {
        key: key.into(),
        value,
        revision,
    }
}

fn captured(revision: i64) -> CapturedEmbeddingConfig {
    CapturedEmbeddingConfig {
        config: EmbeddingConfig {
            api_base: "http://127.0.0.1:5678/v1".into(),
            model: "synthetic-serving-model".into(),
            api_key: None,
            query_prefix: Some("query: ".into()),
            timeout_seconds: 10,
        },
        dim: 3,
        revision,
    }
}

fn managed() -> EmbeddingGenerationSnapshot {
    EmbeddingGenerationSnapshot {
        revision: 12,
        rows: vec![
            row(MODEL, json!("synthetic-serving-model"), 9),
            row(DIM, json!(3), 8),
            row("ai.embeddings.catalog_key", json!("synthetic"), 9),
            row("ai.embeddings.query_prefix", json!("query: "), 9),
            row(
                "ai.embeddings.api_base",
                json!("http://127.0.0.1:5678/v1"),
                9,
            ),
            row(
                COMPLETED,
                json!({
                    "run_id": "3-a1b2c3d4",
                    "committed_revision": 9,
                    "physical_names": {
                        "memories": "memories@3-a1b2c3d4",
                        "tool_embeddings": "tool_embeddings@3-a1b2c3d4"
                    },
                    "old_physical_names": {},
                    "caught_up_watermark": 42,
                    "catalog_key": "synthetic",
                    "target_dim": 3,
                    "target_model": "synthetic-serving-model",
                    "target_query_prefix": "query: ",
                    "target_api_base": "http://127.0.0.1:5678/v1"
                }),
                9,
            ),
            row(
                JOURNAL,
                json!({"physical_names": {
                    "memories": "memories@5-d5e6f7a8",
                    "tool_embeddings": "tool_embeddings@3-a1b2c3d4"
                }}),
                12,
            ),
        ],
    }
}

#[test]
fn managed_targets_include_primary_then_staged_then_completed_once() {
    let snapshot = managed();
    assert_eq!(
        managed_projection_targets(&snapshot, ProjectionSourceKind::Memory, "memories").unwrap(),
        ["memories", "memories@5-d5e6f7a8", "memories@3-a1b2c3d4"]
    );
    assert_eq!(
        managed_projection_targets(
            &snapshot,
            ProjectionSourceKind::Tool,
            "tool_embeddings@3-a1b2c3d4"
        )
        .unwrap(),
        ["tool_embeddings@3-a1b2c3d4"]
    );
}

#[test]
fn serving_binding_keeps_model_and_collection_on_one_revision() {
    let snapshot = managed();
    let result = serving_binding(&snapshot, captured(12), 99);
    assert!(result.is_ok(), "{:?}", result.as_ref().err());
    let binding = result.unwrap();
    assert_eq!(binding.config, captured(12).config);
    assert_eq!(binding.dim, 3);
    assert_eq!(binding.generation, "3-a1b2c3d4");
    assert_eq!(binding.revision, 9);
    assert_eq!(binding.caught_up_watermark, 42);
    assert_eq!(
        binding
            .collection(ProjectionSourceKind::Memory, "memories")
            .unwrap(),
        "memories@3-a1b2c3d4"
    );
    assert!(matches!(
        serving_binding(&snapshot, captured(11), 99),
        Err(EmbeddingGenerationError::InvalidSnapshot)
    ));
    let mut wrong_dim = captured(12);
    wrong_dim.dim = 5;
    assert!(matches!(
        serving_binding(&snapshot, wrong_dim, 99),
        Err(EmbeddingGenerationError::InvalidCompletion)
    ));
}

#[test]
fn managed_binding_rejects_each_mismatched_captured_setting() {
    let snapshot = managed();
    let mut wrong_model = captured(12);
    wrong_model.config.model = "other-model".into();
    let mut wrong_prefix = captured(12);
    wrong_prefix.config.query_prefix = Some("different prefix: ".into());
    let mut wrong_base = captured(12);
    wrong_base.config.api_base = "http://127.0.0.1:5679/v1".into();

    let errors = [wrong_model, wrong_prefix, wrong_base]
        .map(|config| serving_binding(&snapshot, config, 99).err());
    assert!(
        errors
            .iter()
            .all(|error| matches!(error, Some(EmbeddingGenerationError::InvalidCompletion))),
        "expected InvalidCompletion for model, prefix, and base, got {errors:?}"
    );
}

#[test]
fn zero_revision_cannot_prove_a_managed_completion() {
    let mut snapshot = managed();
    find_row(&mut snapshot, COMPLETED).value["committed_revision"] = json!(0);
    let error = serving_binding(&snapshot, captured(12), 0).err();
    assert!(
        matches!(error, Some(EmbeddingGenerationError::InvalidCompletion)),
        "expected InvalidCompletion for zero revision, got {error:?}"
    );
}

#[test]
fn invalid_completion_fences_serving_and_bad_journal_cannot_retarget() {
    let mut snapshot = managed();
    find_row(&mut snapshot, JOURNAL).value = json!({"physical_names": {"memories": 5}});
    let result = serving_binding(&snapshot, captured(12), 0);
    assert!(result.is_ok(), "{:?}", result.as_ref().err());
    let binding = result.unwrap();
    assert_eq!(
        binding
            .collection(ProjectionSourceKind::Memory, "memories")
            .unwrap(),
        "memories@3-a1b2c3d4"
    );
    assert_eq!(
        managed_projection_targets(&snapshot, ProjectionSourceKind::Memory, "memories").unwrap(),
        ["memories", "memories@3-a1b2c3d4"]
    );

    let mut postdated = managed();
    find_row(&mut postdated, MODEL).revision = 10;
    assert!(matches!(
        serving_binding(&postdated, captured(12), 0),
        Err(EmbeddingGenerationError::InvalidCompletion)
    ));

    let mut model_mismatch = managed();
    find_row(&mut model_mismatch, MODEL).value = json!("different-model");
    assert!(matches!(
        serving_binding(&model_mismatch, captured(12), 0),
        Err(EmbeddingGenerationError::InvalidCompletion)
    ));

    let mut future_proof = managed();
    find_row(&mut future_proof, COMPLETED).value["committed_revision"] = json!(13);
    assert!(matches!(
        serving_binding(&future_proof, captured(12), 0),
        Err(EmbeddingGenerationError::InvalidCompletion)
    ));

    let mut missing_collection = managed();
    find_row(&mut missing_collection, COMPLETED).value["physical_names"] = json!({});
    let result = serving_binding(&missing_collection, captured(12), 0);
    assert!(result.is_ok(), "{:?}", result.as_ref().err());
    let binding = result.unwrap();
    assert!(matches!(
        binding.collection(ProjectionSourceKind::Memory, "memories"),
        Err(EmbeddingGenerationError::MissingCollection)
    ));
}

#[test]
fn legacy_binding_keeps_config_revision_and_logical_collection() {
    let snapshot = EmbeddingGenerationSnapshot {
        revision: 12,
        rows: Vec::new(),
    };
    let result = serving_binding(&snapshot, captured(12), 41);
    assert!(result.is_ok(), "{:?}", result.as_ref().err());
    let binding = result.unwrap();
    assert_eq!(binding.generation, "config-revision:12");
    assert_eq!(binding.revision, 12);
    assert_eq!(binding.dim, 3);
    assert_eq!(binding.caught_up_watermark, 41);
    assert_eq!(
        binding
            .collection(ProjectionSourceKind::Memory, "logical-memory")
            .unwrap(),
        "logical-memory"
    );
}

fn find_row<'a>(
    snapshot: &'a mut EmbeddingGenerationSnapshot,
    key: &str,
) -> &'a mut EmbeddingConfigRow {
    snapshot.rows.iter_mut().find(|row| row.key == key).unwrap()
}

#[test]
fn snapshot_reads_global_and_per_row_revisions_with_json_nulls() {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = start_run_database(&guard).expect("start an isolated run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to the run");
    SchemaRunner::new(&mut client, "public")
        .and_then(|mut runner| runner.apply())
        .expect("apply the schema");
    client
        .batch_execute(
            "UPDATE config_state SET revision = 12 WHERE id IS TRUE;
             INSERT INTO config_store (key, value, revision) VALUES
               ('ai.embeddings.dim', '3', 8),
               ('ai.embeddings.query_prefix', 'null', 9),
               ('fixture.unrelated', 'true', 12);",
        )
        .expect("seed the isolated settings");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = Pool::build(
        run.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-embedding-generation".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )
    .unwrap();
    let result = runtime.block_on(EmbeddingGenerationSnapshot::read(&pool));
    assert!(result.is_ok(), "{:?}", result.as_ref().err());
    let snapshot = result.unwrap();
    let values: std::collections::BTreeMap<_, _> = snapshot
        .rows
        .iter()
        .map(|row| (row.key.as_str(), (&row.value, row.revision)))
        .collect();
    assert_eq!(snapshot.revision, 12);
    assert_eq!(values.len(), 2);
    assert_eq!(values[DIM], (&json!(3), 8));
    assert_eq!(values["ai.embeddings.query_prefix"], (&Value::Null, 9));
}
