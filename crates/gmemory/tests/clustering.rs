//! MEM-2 reclustering parity and durable membership against isolated stores.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use gobby_core::{
    config::FalkorConfig,
    falkor::{GraphClient, Row},
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        PublishRefused, config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    project_fence::ProjectWriteFence,
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::graph::{GraphReader, GraphSearch, maintenance_tool_fixture};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

const FIXTURE: &str = include_str!("fixtures/mem2/clustering.json");
const PROJECT: &str = "ab200000-0000-4000-8000-000000000001";
const FOREIGN: &str = "ab200000-0000-4000-8000-000000000002";
const RELATED: &str = "ab200000-0000-4000-8000-000000000003";
const BUDGET: Duration = Duration::from_secs(10);

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        panic!("offline reclustering must not publish frames")
    }
}

struct Fixture {
    graph: GraphClient,
    context: FamilyContext,
    pool: Arc<Pool>,
    _database: RunDatabase,
}

impl Fixture {
    async fn new() -> Self {
        let database = tokio::task::spawn_blocking(|| {
            let url = database_url_for_tests().expect("set isolated test hub URL");
            let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
                .expect("connect to isolated test hub");
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut connection = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut connection, "public")?.apply()?;
                    Ok(())
                },
            )
            .expect("clone isolated reclustering database")
        })
        .await
        .expect("join database fixture");
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-memory-clustering-test".into(),
                    acquire_timeout: Duration::from_secs(2),
                },
            )
            .expect("build isolated pool"),
        );
        {
            let connection = pool.get().await.expect("fixture database connection");
            for (project, name) in [(PROJECT, "Clustering fixture"), (FOREIGN, "Other fixture")] {
                connection
                    .execute(
                        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                        &[&project, &name],
                    )
                    .await
                    .expect("seed fixture project");
            }
        }
        let host = std::env::var("GOBBY_TEST_FALKOR_HOST").expect("set isolated graph host");
        let port = std::env::var("GOBBY_TEST_FALKOR_PORT")
            .expect("set isolated graph port")
            .parse()
            .expect("valid isolated graph port");
        assert_eq!((host.as_str(), port), ("127.0.0.1", 26379));
        let password =
            std::env::var("GOBBY_TEST_FALKOR_PASSWORD").expect("set isolated graph credential");
        let name = format!(
            "mem2_cluster_{}",
            database.name().expect("isolated database name")
        );
        let graph = GraphClient::from_config(
            &FalkorConfig {
                host: host.clone(),
                port,
                password: Some(password.clone()),
            },
            &name,
        )
        .expect("connect private graph");
        let values = json!({
            "databases.falkordb.host": host,
            "databases.falkordb.port": port,
            "databases.falkordb.password": password,
            "databases.falkordb.graph_name": name,
            "databases.falkordb.graph_search": true,
        });
        let (config_publisher, config) = config_channel(ConfigEpoch {
            revision: 0,
            active_values: Arc::new(values.as_object().unwrap().clone()),
        });
        let mut extensions = Extensions::new();
        extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(NoPublisher),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Self {
            graph,
            context,
            pool,
            _database: database,
        }
    }

    fn query(&mut self, cypher: &str, args: &Value) -> Vec<Row> {
        self.graph
            .query(
                cypher,
                Some(
                    args.as_object()
                        .unwrap()
                        .iter()
                        .map(|(k, v)| (k.clone(), v.to_string()))
                        .collect(),
                ),
            )
            .expect("query isolated graph")
    }

    fn seed(&mut self, project: &str, rows: &Value) {
        for row in rows.as_array().unwrap() {
            let embedding = if row[1].is_array() {
                "vecf32($embedding)"
            } else {
                "$embedding"
            };
            self.query(
                &format!("CREATE (e:_Entity {{entity_key: $key, name: $key,
                    entity_type: 'Concept', project_id: $project, is_global: false, cluster_id: 99}})
                    SET e.embedding = {embedding}, e.embedding_dim = $dim"),
                &json!({"key": row[0], "project": project, "embedding": row[1],
                    "dim": row[1].as_array().map(Vec::len)}),
            );
        }
    }

    fn labels(&mut self, project: &str) -> Value {
        Value::Object(
            self.query(
                "MATCH (e:_Entity {project_id: $project})
             RETURN e.entity_key AS entity_key, e.cluster_id AS cluster_id",
                &json!({"project": project}),
            )
            .into_iter()
            .map(|row| {
                (
                    row["entity_key"].as_str().unwrap().to_owned(),
                    row["cluster_id"].clone(),
                )
            })
            .collect(),
        )
    }

    async fn recluster(&self, project: &str, arguments: &Value) -> Value {
        let mut arguments = arguments.clone();
        arguments["project_id"] = json!(project);
        maintenance_tool_fixture(
            &self.context,
            "recluster_knowledge_graph_entities",
            &arguments,
        )
        .await
        .expect("reclustering returned no result")
    }

    fn search(&mut self, expand_clusters: bool) -> Vec<String> {
        let result = GraphReader::default().search(
            &GraphSearch {
                embedding: &[1.0, 0.0, 0.0],
                project_id: Some(PROJECT),
                include_global: false,
                min_score: 0.999_999,
                limit: 10,
                expand_clusters,
            },
            Instant::now(),
            |cypher, args| {
                Ok(self
                    .query(cypher, args)
                    .into_iter()
                    .map(|row| Value::Object(row.into_iter().collect()))
                    .collect())
            },
        );
        result.scored.into_iter().map(|(id, _)| id).collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.graph.delete_graph().is_err() {
            eprintln!("could not delete private reclustering graph during cleanup");
        }
    }
}

fn oracle() -> Value {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("valid Python clustering fixture");
    assert_eq!(fixture["sklearn_version"], "1.8.0");
    fixture
}

fn summary_matches(expected: &Value, actual: &Value) -> bool {
    let expected_silhouette = &expected["quality_metrics"]["silhouette"];
    let actual_silhouette = &actual["quality_metrics"]["silhouette"];
    let silhouette_matches = match (expected_silhouette.as_f64(), actual_silhouette.as_f64()) {
        (Some(expected), Some(actual)) => (expected - actual).abs() <= 1e-9,
        _ => expected_silhouette == actual_silhouette,
    };
    if !silhouette_matches {
        return false;
    }
    let mut expected = expected.clone();
    let mut actual = actual.clone();
    expected["quality_metrics"]["silhouette"] = Value::Null;
    actual["quality_metrics"]["silhouette"] = Value::Null;
    expected == actual
}

fn matches_partition(expected: &Value, labels: &Value, summary: &Value) -> bool {
    &expected["labels"] == labels && summary_matches(&expected["summary"], summary)
}

fn report_summary(mut report: Value, project: &str) -> Value {
    let fields = report.as_object_mut().expect("reclustering report object");
    assert_eq!(fields.remove("success"), Some(json!(true)), "{fields:?}");
    assert_eq!(fields.remove("project_id"), Some(json!(project)));
    report
}

fn tie_inputs_match(case: &Value, rows: &Value) -> bool {
    let vectors: BTreeMap<_, _> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let mut vector: Vec<_> = row[1]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap())
                .collect();
            let norm = vector.iter().map(|x| x * x).sum::<f64>().sqrt();
            vector.iter_mut().for_each(|x| *x /= norm);
            (row[0].as_str().unwrap(), vector)
        })
        .collect();
    let distance = |left: &str, right: &str| {
        vectors[left]
            .iter()
            .zip(&vectors[right])
            .map(|(a, b)| (a - b) * (a - b))
            .sum::<f64>()
            .sqrt()
    };
    let sample_index = case["arguments"]["min_samples"].as_u64().unwrap() as usize - 1;
    let core_distance = |key: &str| {
        let mut distances: Vec<_> = vectors.keys().map(|other| distance(key, other)).collect();
        distances.sort_by(f64::total_cmp);
        distances[sample_index]
    };
    let normalized_bits = json!(
        vectors
            .iter()
            .map(|(key, vector)| {
                (
                    *key,
                    vector
                        .iter()
                        .map(|x| format!("{:016x}", x.to_bits()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<BTreeMap<_, _>>()
    );
    let edges = case["tied_edges"].as_array().unwrap();
    let common = &edges[0]["distance_bits"];
    normalized_bits == case["normalized_bits"]
        && edges.iter().all(|edge| {
            let left = edge["keys"][0].as_str().unwrap();
            let right = edge["keys"][1].as_str().unwrap();
            case["participants"]
                .as_array()
                .unwrap()
                .contains(&json!(left))
                && case["participants"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(right))
                && &edge["distance_bits"] == common
                && json!(format!(
                    "{:016x}",
                    distance(left, right)
                        .max(core_distance(left))
                        .max(core_distance(right))
                        .to_bits()
                )) == *common
        })
}

#[test]
fn oracle_rejects_untied_changes_extra_noise_and_near_ties() {
    let fixture = oracle();
    let symmetric = &fixture["symmetric"];
    let alternatives = symmetric["expected"].as_array().unwrap();
    assert_eq!(alternatives.len(), 2);
    assert!(tie_inputs_match(symmetric, &symmetric["rows"]));
    for expected in alternatives {
        assert!(matches_partition(
            expected,
            &expected["labels"],
            &expected["summary"]
        ));
        for replacement in [json!(1), Value::Null] {
            let mut wrong = expected["labels"].clone();
            wrong["a1"] = replacement;
            assert!(!alternatives.iter().any(|other| matches_partition(
                other,
                &wrong,
                &expected["summary"]
            )));
        }
    }
    let mut near_tie = symmetric["rows"].clone();
    let bridge = near_tie
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row[0] == "t")
        .unwrap();
    bridge[1][0] = json!(0.000_000_001);
    assert!(!tie_inputs_match(symmetric, &near_tie));
}

#[tokio::test]
async fn hdbscan_matches_sklearn_fixture() {
    let fixture = oracle();
    let mut graph = Fixture::new().await;
    let ordinary = &fixture["ordinary"];
    graph.seed(PROJECT, &ordinary["rows"]);
    for (name, case) in ordinary["cases"].as_object().unwrap() {
        let before = graph.labels(PROJECT);
        let report = graph.recluster(PROJECT, &case["arguments"]).await;
        let labels = graph.labels(PROJECT);
        if let Some(error) = case.get("error") {
            assert_eq!(report, json!({"success": false, "error": error}), "{name}");
            assert_eq!(labels, before, "invalid parameters performed a write");
        } else {
            let summary = report_summary(report, PROJECT);
            assert!(
                matches_partition(&case["expected"], &labels, &summary),
                "{name}: {labels}, {summary}"
            );
        }
    }

    let symmetric = &fixture["symmetric"];
    graph.seed(FOREIGN, &symmetric["rows"]);
    let report = graph.recluster(FOREIGN, &symmetric["arguments"]).await;
    let summary = report_summary(report, FOREIGN);
    let labels = graph.labels(FOREIGN);
    assert!(tie_inputs_match(symmetric, &symmetric["rows"]));
    assert!(
        symmetric["expected"]
            .as_array()
            .unwrap()
            .iter()
            .any(|partition| { matches_partition(partition, &labels, &summary) }),
        "symmetric case: {labels}, {summary}"
    );
}

#[tokio::test]
async fn recluster_persists_labels_and_clears_noise() {
    let fixture = oracle();
    let mut graph = Fixture::new().await;
    let persistence = &fixture["persistence"];
    graph.seed(PROJECT, &persistence["rows"]);
    graph.seed(FOREIGN, &fixture["small"]["rows"]);
    let untouched = graph.labels(FOREIGN);
    let report = graph.recluster(PROJECT, &persistence["arguments"]).await;
    let summary = report_summary(report, PROJECT);
    let labels = graph.labels(PROJECT);
    assert!(
        matches_partition(&persistence["expected"], &labels, &summary),
        "{labels}, {summary}"
    );
    assert_eq!(graph.labels(FOREIGN), untouched);

    graph.query(
        "MATCH (e:_Entity {entity_key: 'a1', project_id: $project})
         CREATE (e)-[:MENTIONED_IN]->(:Memory {memory_id: $memory,
            project_id: $project, is_global: false})",
        &json!({"project": PROJECT, "memory": RELATED}),
    );
    assert!(
        graph.search(false).is_empty(),
        "no direct links for the seed entity"
    );
    assert_eq!(
        graph.search(true),
        [RELATED],
        "reader expands persisted cluster membership"
    );

    let report = graph.recluster(FOREIGN, &json!({"min_samples": 99})).await;
    let summary = report_summary(report, FOREIGN);
    let labels = graph.labels(FOREIGN);
    assert!(
        matches_partition(&fixture["small"]["expected"], &labels, &summary),
        "{labels}, {summary}"
    );

    graph.query(
        "MATCH (e:_Entity {project_id: $project}) SET e.cluster_id = 99",
        &json!({"project": PROJECT}),
    );
    let before = graph.labels(PROJECT);
    let pool = Arc::clone(&graph.pool);
    let (acquired, holding) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let fence = tokio::spawn(async move {
        ProjectWriteFence::new(pool)
            .exclusive(PROJECT.parse().unwrap(), BUDGET, async {
                acquired.send(()).unwrap();
                released.await.unwrap();
            })
            .await
    });
    holding.await.expect("hold project purge fence");
    let refused = graph.recluster(PROJECT, &json!({})).await;
    release.send(()).expect("release project purge fence");
    fence
        .await
        .expect("join project purge fence")
        .expect("exclusive fence");
    assert_eq!(refused["success"], false);
    assert_eq!(
        graph.labels(PROJECT),
        before,
        "refused recluster changed labels"
    );
}
