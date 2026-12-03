use std::time::{Duration, Instant};

use gobby_memory::graph::{
    EntityVector, GraphQueryError, GraphReader, GraphSearch, merge_graph_memories,
    rank_entity_vectors,
};
use serde_json::{Value, json};

fn project_search() -> GraphSearch<'static> {
    GraphSearch {
        embedding: &[1.0, 0.0, 0.0],
        project_id: Some(super::PROJECT),
        include_global: false,
        limit: 3,
        min_score: 0.653,
        expand_clusters: true,
    }
}

fn assert_vector_query(cypher: &str, params: &Value) {
    for predicate in [
        "node.project_id = $project_id",
        "node.is_global = false",
        "$include_global AND node.is_global = true",
        "node.embedding_dim = $dim",
        "vec.cosineDistance(node.embedding, vecf32($embedding))",
        ">= $min_score",
        "ORDER BY distance ASC",
        "LIMIT $limit",
    ] {
        assert!(cypher.contains(predicate), "missing {predicate}");
    }
    assert_eq!(params["embedding"], json!([1.0, 0.0, 0.0]));
    assert_eq!(params["dim"], 3);
    assert_eq!(params["min_score"], 0.653);
    assert_eq!(params["limit"], 3);
}

#[test]
fn graph_reader_uses_scoped_queries_and_attributes_expansion() {
    let request = project_search();
    let mut reader = GraphReader::default();
    let result = reader.search(&request, Instant::now(), |cypher, params| {
        assert_eq!(params["project_id"], super::PROJECT);
        assert_eq!(params["include_global"], false);
        if cypher.contains("vec.cosineDistance") {
            assert_vector_query(cypher, params);
            return Ok(vec![
                json!({"entity_key": "selected", "name": "Selected", "project_id": super::PROJECT, "score": 0.9}),
                json!({"entity_key": "unnamed", "project_id": super::PROJECT, "score": 0.8}),
                json!({"entity_key": "foreign", "name": "Foreign", "project_id": "outside", "score": 1.0}),
            ]);
        }
        if cypher.contains("AS related_entity_key") {
            assert_eq!(params["source_keys"], json!(["selected"]));
            assert!(cypher.contains("neighbor.is_global = false"));
            return Ok(vec![json!({
                "source_key": "selected", "related_entity_key": "neighbor",
                "edge_weight": 0.8, "raw_weight": 0.8, "edge_support": 5,
            })]);
        }
        if cypher.contains("source.cluster_id") {
            assert_eq!(params["source_keys"], json!(["selected", "neighbor"]));
            assert_eq!(params["excluded_keys"], json!(["selected", "neighbor"]));
            assert_eq!(params["limit"], 6);
            return Ok(vec![json!({"entity_key": "cluster", "cluster_id": 7})]);
        }
        if cypher.contains("$memory_link_limit") {
            assert_eq!(params["memory_link_limit"], 12);
            assert!(cypher.contains("ORDER BY m.updated_at DESC"));
            assert!(cypher.contains("m.is_global = false"));
            return Ok(vec![
                json!({"entity_key": "selected", "memory_id": "direct"}),
                json!({"entity_key": "unnamed", "memory_id": "discarded"}),
            ]);
        }
        if cypher.contains("m.memory_id IN $memory_ids") {
            assert_eq!(params["entity_keys"], json!(["neighbor"]));
            return Ok(vec![json!({"entity_key": "neighbor", "memory_id": "related"})]);
        }
        assert!(cypher.contains("ORDER BY updated_at DESC"), "{cypher}");
        assert_eq!(params["entity_keys"], json!(["neighbor", "cluster"]));
        Ok(vec![json!({"memory_id": "related"}), json!({"memory_id": "clustered"})])
    });

    let ids: Vec<_> = result.scored.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["direct", "related", "clustered"]);
    for ((_, score), expected) in result.scored.iter().zip([0.9, 0.81, 0.81]) {
        assert!((score - expected).abs() < 1e-9);
    }
    assert_eq!(result.component_map.len(), 1);
    let related = &result.component_map["related"];
    assert_eq!(related["edge_weight_blend"], 0.8);
    assert_eq!(related["edge_decay_factor"], 1.0);
    assert_eq!(related["edge_support_norm"], 1.0);
}

#[test]
fn graph_traversal_timeouts_keep_direct_results_and_trigger_cooldown() {
    let request = project_search();
    let mut reader = GraphReader::default();
    let now = Instant::now();
    let mut traversals = 0;
    for (elapsed, expected_traversals) in [(0, 1), (1, 2), (2, 3), (61, 3), (62, 4)] {
        let result = reader.search(
            &request,
            now + Duration::from_secs(elapsed),
            |cypher, params| {
                if cypher.contains("vec.cosineDistance") {
                    assert_vector_query(cypher, params);
                    return Ok(vec![json!({
                        "entity_key": "selected", "name": "Selected", "project_id": super::PROJECT,
                        "score": 0.9,
                    })]);
                }
                if cypher.contains("AS related_entity_key") {
                    traversals += 1;
                    return Err(GraphQueryError::Timeout);
                }
                assert!(cypher.contains("$memory_link_limit"), "{cypher}");
                Ok(vec![
                    json!({"entity_key": "selected", "memory_id": "direct"}),
                ])
            },
        );
        assert_eq!(result.scored, [(String::from("direct"), 0.9)]);
        assert!(result.component_map.is_empty());
        assert_eq!(traversals, expected_traversals);
    }

    let empty = reader.search(&request, now, |cypher, _| {
        assert!(cypher.contains("vec.cosineDistance"), "{cypher}");
        Err(GraphQueryError::Timeout)
    });
    assert!(empty.scored.is_empty());
}

#[test]
fn non_timeout_graph_failure_resets_the_traversal_breaker() {
    let request = GraphSearch {
        expand_clusters: false,
        ..project_search()
    };
    let mut reader = GraphReader::default();
    let now = Instant::now();
    let mut traversals = 0;
    let outcomes = [
        Err(GraphQueryError::Timeout),
        Err(GraphQueryError::Timeout),
        Err(GraphQueryError::Unavailable),
        Err(GraphQueryError::Timeout),
        Ok(Vec::new()),
    ];
    for (attempt, outcome) in outcomes.into_iter().enumerate() {
        let mut outcome = Some(outcome);
        let result = reader.search(&request, now, |cypher, params| {
            if cypher.contains("vec.cosineDistance") {
                assert_vector_query(cypher, params);
                return Ok(vec![json!({
                    "entity_key": "selected", "name": "Selected", "project_id": super::PROJECT,
                    "score": 0.9,
                })]);
            }
            if cypher.contains("AS related_entity_key") {
                traversals += 1;
                return outcome.take().expect("one traversal per search");
            }
            assert!(cypher.contains("$memory_link_limit"), "{cypher}");
            Ok(vec![
                json!({"entity_key": "selected", "memory_id": "direct"}),
            ])
        });
        assert_eq!(result.scored, [(String::from("direct"), 0.9)]);
        assert_eq!(traversals, attempt + 1, "expected traversal after a reset");
    }
}

#[test]
fn entity_vector_search_skips_other_dimensions() {
    let entities = [
        EntityVector {
            key: "old-generation",
            project_id: Some("project"),
            vector: &[1.0, 0.0, 0.0],
        },
        EntityVector {
            key: "aligned",
            project_id: Some("project"),
            vector: &[1.0, 0.0],
        },
        EntityVector {
            key: "dissimilar",
            project_id: Some("project"),
            vector: &[0.0, 1.0],
        },
    ];
    assert_eq!(
        rank_entity_vectors(&[1.0, 0.0], &entities, Some("project"), false, 10, 0.5),
        [("aligned", 1.0)],
    );
}

#[test]
fn graph_scope_weights_and_clusters_match_python() {
    let entities = [
        EntityVector {
            key: "selected",
            project_id: Some("project"),
            vector: &[1.0, 0.0],
        },
        EntityVector {
            key: "foreign",
            project_id: Some("foreign"),
            vector: &[1.0, 0.0],
        },
        EntityVector {
            key: "global",
            project_id: None,
            vector: &[0.6, 0.8],
        },
    ];
    let ranked = rank_entity_vectors(&[1.0, 0.0], &entities, Some("project"), true, 10, 0.5);
    assert_eq!(
        ranked.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
        ["selected", "global"]
    );
    assert_eq!(
        merge_graph_memories(
            &[("direct", 1.0), ("shared", 0.6)],
            &["shared", "one-hop", "cluster"],
            1.0,
            4,
        ),
        [
            ("direct".into(), 1.0),
            ("shared".into(), 0.9),
            ("one-hop".into(), 0.9),
            ("cluster".into(), 0.9)
        ],
    );
}
