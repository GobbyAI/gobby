use super::*;
use crate::fence_tests::{Fixture, PROJECT, SOURCE};
use gobby_core::{falkor::GraphClient, family::ConfigEpoch};
use gobby_test_support::falkor_store::isolated_falkor;
use std::time::Duration;

const STATE: &str =
    "SELECT graph_status || ':' || graph_attempts::text FROM memories WHERE content = 'Source'";

async fn pending(fixture: &Fixture) -> Memory {
    fixture.execute("UPDATE memories SET graph_status = 'pending', graph_processed = false, graph_attempts = 0").await;
    let row = fixture.pool.get().await.unwrap().query_one(
        "SELECT id, project_id, is_global, content, updated_at::text FROM memories WHERE id = $1", &[&SOURCE]
    ).await.unwrap();
    Memory::from_row(row).unwrap()
}

fn success() -> Outcome {
    Outcome {
        status: Status::Success,
        errors: Vec::new(),
    }
}

struct Graph(GraphRead);

impl Graph {
    fn new() -> Self {
        let isolated = isolated_falkor()
            .unwrap()
            .expect("configure the isolated graph");
        let settings = json!({
            "databases.falkordb.host": isolated.host,
            "databases.falkordb.port": isolated.port,
            "databases.falkordb.password": isolated.password,
            "databases.falkordb.graph_name": format!("memory_fence_{}", Uuid::new_v4().simple())
        });
        let epoch = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(settings.as_object().unwrap().clone()),
        };
        Self(
            crate::config::SearchSettings::from_epoch(epoch)
                .graph_store()
                .unwrap(),
        )
    }

    async fn write(&self, service: &Maintenance) -> Outcome {
        let update = GraphUpdate {
            memory: SOURCE,
            owner: PROJECT,
            scope: GraphScope::new(PROJECT, false),
            entities: vec![writer::Entity {
                key: "fixture".into(),
                name: "Fixture".into(),
                kind: "concept".into(),
            }],
            relations: vec![],
            outdated: vec![],
            vectors: Vectors::new(),
            weighted: false,
        };
        service
            .apply_update(self.0.clone(), update, vec![], &Map::new())
            .await
    }

    async fn mentions(&self) -> i64 {
        writer::graph_operation(self.0.clone(), |client| {
            let rows = writer::query(
                client,
                "MATCH (e:_Entity)-[:MENTIONED_IN]->(m:Memory) RETURN count(m) AS total",
                &json!({}),
            )?;
            Ok(rows[0]["total"].as_i64().unwrap())
        })
        .await
        .unwrap()
    }
}

impl Drop for Graph {
    fn drop(&mut self) {
        let _ = GraphClient::from_config(&self.0.config, &self.0.name)
            .and_then(|mut client| client.delete_graph());
    }
}

#[tokio::test]
async fn pending_rebuild() {
    let fixture = Fixture::new().await;
    let service = Maintenance::new(&fixture.context).unwrap();
    let processed = fixture
        .check(
            "SELECT graph_processed::text FROM memories WHERE content = 'Source'",
            async || {
                let guard = Arc::new(Arc::clone(&service.graph_exclusion).lock_owned().await);
                let _ = service
                    .pending_rebuild(Some(PROJECT), Selection::Capped, guard)
                    .await;
            },
        )
        .await;
    assert_eq!(processed, "false");
}

#[tokio::test]
async fn process_memory() {
    let fixture = Fixture::new().await;
    fixture.execute("INSERT INTO prompts (id, name, content, variables, scope)
        SELECT gen_random_uuid(), name, 'fixture', '{}', 'global'
        FROM unnest(ARRAY['memory/extract_entities','memory/extract_relations','memory/delete_relations']) name").await;
    let memory = pending(&fixture).await;
    fixture
        .execute("UPDATE memories SET graph_processed = true")
        .await;
    let service = Maintenance::new(&fixture.context).unwrap();
    let settings = json!({"databases.falkordb.host":"127.0.0.1",
        "databases.falkordb.port": 1, "databases.falkordb.password":"fixture"});
    let epoch = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(settings.as_object().unwrap().clone()),
    };
    let run = GraphRun {
        config: crate::config::SearchSettings::from_epoch(epoch.clone())
            .graph_store()
            .unwrap(),
        generation: Extractor::new(
            &fixture.store,
            &epoch.active_values,
            GraphPrompts::load(&fixture.store).await.unwrap(),
        ),
        values: epoch.active_values,
        selection: Selection::Capped,
    };
    let processed = fixture
        .check(
            "SELECT graph_processed::text FROM memories WHERE content = 'Source'",
            async || {
                let guard = Arc::new(Arc::clone(&service.graph_exclusion).lock_owned().await);
                let _ = service.process_memory(&run, &memory, guard).await;
            },
        )
        .await;
    assert_eq!(processed, "false");
}

#[tokio::test]
async fn takeover_while_waiting_for_row_stops_graph_work() {
    let fixture = Fixture::new().await;
    let memory = pending(&fixture).await;
    let mut db = fixture.pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    tx.query_one(
        "SELECT id FROM memories WHERE id = $1 FOR UPDATE",
        &[&SOURCE],
    )
    .await
    .unwrap();
    let mut session = fixture.pool.dedicated_session().await.unwrap();
    let capture = fixture.pool.capture_fence();
    let waiting =
        capture
            .clone()
            .scope(apply_locked(&fixture.pool, &mut session, &memory, async {
                panic!("old owner reached graph work")
            }));
    let takeover = async {
        // Wait for an actual blocked row request, not a timing guess.
        loop {
            let blocked: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND
                 locktype = 'transactionid' AND transactionid::text = pg_current_xact_id()::text)",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
        fixture.supersede().await;
        tx.commit().await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(waiting, takeover)
    })
    .await
    .expect("observe and release the row waiter");
    assert!(result.is_err());
    assert!(capture.refused());
    assert_eq!(fixture.state(STATE).await, "pending:0");
}

#[tokio::test]
async fn takeover_during_graph_work_leaves_pending_for_retry() {
    let fixture = Fixture::new().await;
    let memory = pending(&fixture).await;
    let capture = fixture.pool.capture_fence();
    let service = Maintenance::new(&fixture.context).unwrap();
    let graph = Graph::new();
    let mut session = fixture.pool.dedicated_session().await.unwrap();
    let (version, outcome) = capture
        .clone()
        .scope(apply_locked(&fixture.pool, &mut session, &memory, async {
            let outcome = graph.write(&service).await;
            assert!(outcome.status.completed());
            fixture.supersede().await;
            outcome
        }))
        .await
        .unwrap()
        .unwrap();
    assert!(
        capture
            .clone()
            .scope(settle(
                &fixture.pool,
                &mut session,
                &memory,
                &version,
                outcome,
                3
            ))
            .await
            .is_err()
    );
    assert!(capture.refused());
    assert_eq!(fixture.state(STATE).await, "pending:0");
    assert_eq!(graph.mentions().await, 1);
    let (version, outcome) =
        apply_locked(&fixture.pool, &mut session, &memory, graph.write(&service))
            .await
            .unwrap()
            .unwrap();
    let result = settle(&fixture.pool, &mut session, &memory, &version, outcome, 3)
        .await
        .unwrap();
    assert!(result.status.completed());
    assert_eq!(graph.mentions().await, 1);
    assert_eq!(fixture.state(STATE).await, "completed:0");
}

#[tokio::test]
async fn settlement_cannot_clear_new_pending_work() {
    for edit in [
        "UPDATE memories SET graph_attempts = 1 WHERE content = 'Source'",
        "UPDATE memories SET updated_at = updated_at + interval '1 second' WHERE content = 'Source'",
        "UPDATE memories SET is_global = true WHERE content = 'Source'",
    ] {
        let fixture = Fixture::new().await;
        let memory = pending(&fixture).await;
        let mut session = fixture.pool.dedicated_session().await.unwrap();
        let (version, outcome) =
            apply_locked(&fixture.pool, &mut session, &memory, async { success() })
                .await
                .unwrap()
                .unwrap();
        fixture.execute(edit).await;
        let before = fixture.state(STATE).await;
        let result = settle(&fixture.pool, &mut session, &memory, &version, outcome, 3)
            .await
            .unwrap();
        assert!(matches!(result.status, Status::Retryable), "{edit}");
        assert_eq!(fixture.state(STATE).await, before, "{edit}");
    }
}
