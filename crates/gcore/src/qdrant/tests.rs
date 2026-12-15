use super::*;
use crate::config::QdrantConfig;
use crate::degradation::ServiceState;
use crate::test_http::{RequestHandle, read_http_request, spawn_json_response_with_status};
use serde_json::{Map, Value, json};
use std::io::{self, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

#[test]
fn payload_schema_is_opaque() {
    let mut payload = Map::new();
    payload.insert("symbol_id".to_string(), json!("sym-1"));
    payload.insert("wiki".to_string(), json!({"topic": "rust"}));

    let upsert = UpsertRequest {
        id: "point-1".to_string(),
        vector: vec![0.25, 0.5],
        payload: payload.clone(),
    };
    let search = SearchRequest {
        vector: vec![0.25, 0.5],
        limit: 5,
        filter: Some(json!({"must": [{"key": "kind", "match": {"value": "fn"}}]})),
    };

    assert_eq!(upsert.payload, payload);
    assert_eq!(search.filter.as_ref().unwrap()["must"][0]["key"], "kind");
}

#[test]
fn with_qdrant_degradation_contract() {
    let config = QdrantConfig {
        url: Some("http://localhost:6333".to_string()),
        api_key: None,
    };
    let missing_url = QdrantConfig {
        url: None,
        api_key: None,
    };

    assert_eq!(
        with_qdrant(None, vec!["default"], |_| Ok(vec!["value"])).unwrap(),
        (vec!["default"], ServiceState::NotConfigured)
    );
    assert_eq!(
        with_qdrant(Some(&missing_url), 7, |_| Ok(9)).unwrap(),
        (7, ServiceState::NotConfigured)
    );
    assert_eq!(
        with_qdrant(Some(&config), "default", |_| Ok("value")).unwrap(),
        ("value", ServiceState::Available)
    );

    let err = with_qdrant(Some(&config), 0, |_| anyhow::bail!("qdrant failed"))
        .expect_err("closure errors propagate");
    assert_eq!(err.to_string(), "qdrant failed");
}

#[test]
fn sync_search_from_cli_path() {
    let (base_url, request_handle) = spawn_qdrant_response(
        200,
        json!({
            "result": [
                {
                    "id": "point-1",
                    "score": 0.93,
                    "payload": {"symbol_id": "sym-1", "kind": "function"}
                }
            ]
        }),
    );
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: Some("secret-key".to_string()),
    };

    let hits = search(
        &config,
        "code_symbols_project",
        SearchRequest {
            vector: vec![0.1, 0.2],
            limit: 3,
            filter: Some(json!({"must": []})),
        },
    )
    .expect("search succeeds");
    let request = request_handle.join().expect("request thread").unwrap();

    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "point-1");
    assert_eq!(hits[0].score, 0.93);
    assert_eq!(hits[0].payload["symbol_id"], "sym-1");
    assert!(request.contains("POST /collections/code_symbols_project/points/search HTTP/1.1"));
    assert!(request.contains("api-key: secret-key"));
    assert!(request.contains(r#""with_payload":true"#));
}

#[test]
fn with_qdrant_search_composition() {
    let (base_url, request_handle) = spawn_qdrant_response(
        200,
        json!({"result": [{"id": "point-1", "score": 0.5, "payload": {}}]}),
    );
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };

    let (hits, state) = with_qdrant(Some(&config), vec![], |cfg| {
        search(
            cfg,
            "collection",
            SearchRequest {
                vector: vec![0.1],
                limit: 1,
                filter: None,
            },
        )
    })
    .expect("composed search");
    request_handle.join().expect("request thread").unwrap();

    assert_eq!(state, ServiceState::Available);
    assert_eq!(hits[0].id, "point-1");
}

#[test]
fn upsert_requires_completed_qdrant_operation() {
    let (base_url, request_handle) = spawn_qdrant_response(
        200,
        json!({"result": {"operation_id": 17, "status": "completed"}, "status": "ok"}),
    );
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };

    let result = upsert(
        &config,
        "collection",
        vec![UpsertRequest {
            id: "point-1".to_string(),
            vector: vec![0.1],
            payload: Map::new(),
        }],
    )
    .expect("completed upsert succeeds");
    let request = request_handle.join().expect("request thread").unwrap();

    assert_eq!(
        result,
        UpsertResult {
            operation_id: Some(17),
            status: "completed".to_string()
        }
    );
    assert!(request.contains("PUT /collections/collection/points?wait=true HTTP/1.1"));
}

#[test]
fn upsert_batched_splits_points_by_batch_size() {
    let responses = vec![
        (
            200,
            json!({"result": {"operation_id": 17, "status": "completed"}, "status": "ok"}),
        ),
        (
            200,
            json!({"result": {"operation_id": 18, "status": "completed"}, "status": "ok"}),
        ),
        (
            200,
            json!({"result": {"operation_id": 19, "status": "completed"}, "status": "ok"}),
        ),
    ];
    let (base_url, request_handle) = spawn_qdrant_responses(responses);
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };
    let points = (0..5)
        .map(|index| UpsertRequest {
            id: format!("point-{index}"),
            vector: vec![index as f32],
            payload: Map::new(),
        })
        .collect();

    let upserted =
        upsert_batched_with_size(&config, "collection", points, 2).expect("batched upsert");
    let requests = request_handle
        .join()
        .expect("request thread")
        .expect("requests");

    assert_eq!(upserted, 5);
    assert_eq!(requests.len(), 3);
    assert!(requests[0].contains(r#""point-0""#));
    assert!(requests[0].contains(r#""point-1""#));
    assert!(!requests[0].contains(r#""point-2""#));
    assert!(requests[1].contains(r#""point-2""#));
    assert!(requests[1].contains(r#""point-3""#));
    assert!(requests[2].contains(r#""point-4""#));
}

#[test]
fn upsert_rejects_non_completed_qdrant_operation() {
    let (base_url, request_handle) = spawn_qdrant_response(
        200,
        json!({"result": {"operation_id": 18, "status": "acknowledged"}, "status": "ok"}),
    );
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };

    let err = upsert(
        &config,
        "collection",
        vec![UpsertRequest {
            id: "point-1".to_string(),
            vector: vec![0.1],
            payload: Map::new(),
        }],
    )
    .expect_err("acknowledged upsert is not complete");
    request_handle.join().expect("request thread").unwrap();

    match err.downcast_ref::<QdrantError>() {
        Some(QdrantError::OperationStatus {
            operation,
            operation_status,
            collection,
            request,
        }) => {
            assert_eq!(*operation, "upsert");
            assert_eq!(operation_status, "acknowledged");
            assert_eq!(collection.as_deref(), Some("collection"));
            assert_eq!(
                request.as_deref(),
                Some("PUT /collections/collection/points?wait=true")
            );
        }
        Some(other) => panic!("expected QdrantError::OperationStatus, got {other:?}"),
        None => panic!("expected QdrantError::OperationStatus, got {err}"),
    }
}

#[test]
fn qdrant_single_state_boundary() {
    let missing_url = QdrantConfig {
        url: None,
        api_key: None,
    };
    let (default_hits, state) = with_qdrant(Some(&missing_url), Vec::<SearchHit>::new(), |_| {
        unreachable!("search should not run without qdrant url")
    })
    .expect("missing url degrades");
    assert_eq!(default_hits.len(), 0);
    assert_eq!(state, ServiceState::NotConfigured);

    let (base_url, request_handle) =
        spawn_qdrant_response(503, json!({"status": "service unavailable"}));
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };
    let (hits, state) = with_qdrant(Some(&config), Vec::<SearchHit>::new(), |cfg| {
        search(
            cfg,
            "collection",
            SearchRequest {
                vector: vec![0.1],
                limit: 1,
                filter: None,
            },
        )
    })
    .expect("http errors degrade out of qdrant boundary");
    request_handle.join().expect("request thread").unwrap();

    assert!(hits.is_empty());
    assert!(matches!(
        state,
        ServiceState::Unreachable { ref message }
            if message.contains("Qdrant search failed for collection `collection`")
                && message.contains("HTTP 503")
    ));
}

#[test]
fn qdrant_http_failures_are_typed_errors() {
    let (search_url, search_handle) =
        spawn_qdrant_response(503, json!({"status": "service unavailable"}));
    let search_config = QdrantConfig {
        url: Some(search_url),
        api_key: None,
    };
    let err = search(
        &search_config,
        "collection",
        SearchRequest {
            vector: vec![0.1],
            limit: 1,
            filter: None,
        },
    )
    .expect_err("search HTTP failure is typed");
    search_handle
        .join()
        .expect("search request thread")
        .unwrap();
    match err.downcast_ref::<QdrantError>() {
        Some(QdrantError::HttpStatus {
            operation,
            status,
            body,
            collection,
            request,
        }) => {
            assert_eq!(*operation, "search");
            assert_eq!(*status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
            assert!(body.contains("service unavailable"));
            assert_eq!(collection.as_deref(), Some("collection"));
            assert_eq!(
                request.as_deref(),
                Some("POST /collections/collection/points/search")
            );
        }
        Some(other) => panic!("expected QdrantError::HttpStatus, got {other:?}"),
        None => panic!("expected QdrantError, got {err}"),
    }

    let (upsert_url, upsert_handle) = spawn_qdrant_response(500, json!({"status": "boom"}));
    let upsert_config = QdrantConfig {
        url: Some(upsert_url),
        api_key: None,
    };
    let err = upsert(
        &upsert_config,
        "collection",
        vec![UpsertRequest {
            id: "point-1".to_string(),
            vector: vec![0.1],
            payload: Map::new(),
        }],
    )
    .expect_err("upsert HTTP failure is typed");
    upsert_handle
        .join()
        .expect("upsert request thread")
        .unwrap();
    match err.downcast_ref::<QdrantError>() {
        Some(QdrantError::HttpStatus {
            operation,
            status,
            body,
            collection,
            request,
        }) => {
            assert_eq!(*operation, "upsert");
            assert_eq!(*status, reqwest::StatusCode::INTERNAL_SERVER_ERROR);
            assert!(body.contains("boom"));
            assert_eq!(collection.as_deref(), Some("collection"));
            assert_eq!(
                request.as_deref(),
                Some("PUT /collections/collection/points?wait=true")
            );
        }
        Some(other) => panic!("expected QdrantError::HttpStatus, got {other:?}"),
        None => panic!("expected QdrantError, got {err}"),
    }
}

#[test]
fn qdrant_http_status_unreachable_only_for_server_errors() {
    let client_error = anyhow::Error::new(QdrantError::HttpStatus {
        operation: "search",
        status: reqwest::StatusCode::BAD_REQUEST,
        body: "bad request".to_string(),
        collection: None,
        request: None,
    });
    let server_error = anyhow::Error::new(QdrantError::HttpStatus {
        operation: "search",
        status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        body: "boom".to_string(),
        collection: None,
        request: None,
    });

    assert!(!is_qdrant_unreachable(&client_error));
    assert!(is_qdrant_unreachable(&server_error));
}

#[test]
fn qdrant_collection_schema_rejects_named_or_unrecognized_vectors() {
    let expected = VectorCollectionSchema {
        size: 3,
        distance: "Cosine".to_string(),
    };
    for data in [
        json!({"result":{"config":{"params":{"vectors":{"default":{"size":3,"distance":"Cosine"}}}}}}),
        json!({"result":{"config":{"params":{}}}}),
    ] {
        let found = parse_collection_schema(&data);
        let error = ensure_compatible_collection("test", &expected, &found)
            .expect_err("incomplete schema should be rejected");
        assert!(error.to_string().contains("incompatible schema"));
    }
}

#[test]
fn collection_lifecycle_ensures_schema_and_deletes_filtered_points() {
    let (schema_url, schema_handle) = spawn_qdrant_response(
        200,
        json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}),
    );
    let config = QdrantConfig {
        url: Some(schema_url),
        api_key: Some("secret".to_string()),
    };

    let schema = ensure_collection(
        &config,
        "gwiki_project_project-1",
        VectorCollectionSchema {
            size: 3,
            distance: "Cosine".to_string(),
        },
    )
    .expect("existing collection should be reused");
    let request = schema_handle
        .join()
        .expect("schema request thread")
        .unwrap();
    assert!(request.starts_with("GET /collections/gwiki_project_project-1 HTTP/1.1"));
    assert!(request.contains("api-key: secret"));
    assert_eq!(schema.size, 3);
    assert_eq!(schema.distance, "Cosine");

    let filter = json!({
        "must": [
            {"key": "namespace", "match": {"value": "gwiki"}},
            {"key": "scope_kind", "match": {"value": "project"}},
            {"key": "project_id", "match": {"value": "project-1"}},
            {"key": "path", "match": {"value": "notes/page.md"}}
        ]
    });
    let (delete_url, delete_handle) = spawn_qdrant_response(
        200,
        json!({"status": "ok", "result": {"status": "completed"}}),
    );
    let config = QdrantConfig {
        url: Some(delete_url),
        api_key: None,
    };

    delete_points_by_filter(&config, "gwiki_project_project-1", filter).expect("delete by filter");
    let request = delete_handle
        .join()
        .expect("delete request thread")
        .unwrap();
    assert!(
        request.starts_with(
            "POST /collections/gwiki_project_project-1/points/delete?wait=true HTTP/1.1"
        )
    );
    assert!(request.contains("\"path\""));
    assert!(request.contains("\"notes/page.md\""));

    for body in [
        json!({"status": "ok"}),
        json!({"status": "ok", "result": {}}),
        json!({"status": "ok", "result": {"status": 7}}),
    ] {
        let (delete_url, delete_handle) = spawn_qdrant_response(200, body);
        let config = QdrantConfig {
            url: Some(delete_url),
            api_key: None,
        };
        let error =
            delete_points_by_filter(&config, "gwiki_project_project-1", json!({"must": []}))
                .expect_err("malformed delete operation status should fail");
        assert!(error.downcast_ref::<QdrantError>().is_some());
        delete_handle
            .join()
            .expect("delete request thread")
            .unwrap();
    }
}

#[test]
fn point_writes_by_id_require_a_completed_operation() {
    let ids = ["point-1".to_string(), "point-2".to_string()];
    let payload = Map::from_iter([("memory_type".to_string(), json!("fact"))]);
    let run = |status, body, update: bool| {
        let (url, handle) = spawn_qdrant_response(status, body);
        let config = QdrantConfig {
            url: Some(url),
            api_key: None,
        };
        let result = if update {
            set_payload(&config, "memories", &ids, &payload)
        } else {
            delete_points(&config, "memories", &ids)
        };
        (result, handle.join().expect("request thread").unwrap())
    };
    let sent = |request: &str| -> Value {
        let (_, body) = request.split_once("\r\n\r\n").expect("request body");
        serde_json::from_str(body).expect("JSON body")
    };
    let completed = json!({"status": "ok", "result": {"status": "completed"}});
    let acknowledged = json!({"status": "ok", "result": {"status": "acknowledged"}});

    let (result, request) = run(200, completed.clone(), false);
    result.expect("delete by ID");
    assert!(request.starts_with("POST /collections/memories/points/delete?wait=true HTTP/1.1"));
    assert_eq!(sent(&request), json!({"points": ["point-1", "point-2"]}));

    let (result, request) = run(200, completed, true);
    result.expect("payload update");
    assert!(request.starts_with("POST /collections/memories/points/payload?wait=true HTTP/1.1"));
    assert_eq!(
        sent(&request),
        json!({"payload": {"memory_type": "fact"}, "points": ["point-1", "point-2"]})
    );

    for update in [false, true] {
        let (result, _) = run(200, acknowledged.clone(), update);
        let error = result.expect_err("an unfinished operation fails");
        assert!(matches!(
            error.downcast_ref(),
            Some(QdrantError::OperationStatus { operation_status, .. })
                if operation_status == "acknowledged"
        ));
    }

    // A missing collection holds nothing to delete, but a payload update did not happen.
    let missing = json!({"status": {"error": "Not found"}});
    run(404, missing.clone(), false).0.expect("already deleted");
    run(404, missing, true).0.expect_err("nothing was updated");
}

#[test]
fn concurrent_collection_creation_reuses_only_compatible_schema() {
    let (url, handle) = spawn_qdrant_responses(vec![
        (404, json!({"status": "not found"})),
        (409, json!({"status": "already exists"})),
        (
            200,
            json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}),
        ),
    ]);
    let config = QdrantConfig {
        url: Some(url),
        api_key: None,
    };
    let schema = ensure_collection(
        &config,
        "collection",
        VectorCollectionSchema {
            size: 3,
            distance: "Cosine".into(),
        },
    )
    .expect("concurrent creator installed compatible schema");
    assert_eq!(schema.size, 3);
    assert_eq!(schema.distance, "Cosine");
    let requests = handle.join().unwrap().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].starts_with("GET /collections/collection HTTP/1.1"));
    assert!(requests[1].starts_with("PUT /collections/collection HTTP/1.1"));
    assert!(requests[2].starts_with("GET /collections/collection HTTP/1.1"));
}

#[test]
fn concurrent_collection_creation_rejects_incompatible_or_missing_schema() {
    for (status, body) in [
        (
            200,
            json!({"result": {"config": {"params": {"vectors": {"size": 4, "distance": "Cosine"}}}}}),
        ),
        (
            200,
            json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Dot"}}}}}),
        ),
        (
            200,
            json!({"result": {"config": {"params": {"vectors": {}}}}}),
        ),
        (404, json!({"status": "not found"})),
        (503, json!({"status": "service unavailable"})),
    ] {
        let (url, handle) = spawn_qdrant_responses(vec![
            (404, json!({"status": "not found"})),
            (409, json!({"status": "already exists"})),
            (status, body),
        ]);
        let config = QdrantConfig {
            url: Some(url),
            api_key: None,
        };
        let error = ensure_collection(
            &config,
            "collection",
            VectorCollectionSchema {
                size: 3,
                distance: "Cosine".into(),
            },
        )
        .expect_err("conflict cannot conceal an unusable collection");
        assert_eq!(handle.join().unwrap().unwrap().len(), 3);
        if status == 404 {
            assert!(matches!(
                error.downcast_ref::<QdrantError>(),
                Some(QdrantError::HttpStatus {
                    status: StatusCode::CONFLICT,
                    ..
                })
            ));
        } else if status == 503 {
            assert!(matches!(
                error.downcast_ref::<QdrantError>(),
                Some(QdrantError::HttpStatus {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    ..
                })
            ));
        } else {
            assert!(error.to_string().contains("schema"), "{error}");
        }
    }
}

#[test]
fn collection_creation_preserves_non_conflict_failures() {
    for status in [400, 401, 500] {
        let (url, handle) = spawn_qdrant_responses(vec![
            (404, json!({"status": "not found"})),
            (status, json!({"status": "create rejected"})),
        ]);
        let config = QdrantConfig {
            url: Some(url),
            api_key: None,
        };
        let error = ensure_collection(
            &config,
            "collection",
            VectorCollectionSchema {
                size: 3,
                distance: "Cosine".into(),
            },
        )
        .expect_err("other create failures must remain errors");
        assert_eq!(handle.join().unwrap().unwrap().len(), 2);
        assert!(
            matches!(error.downcast_ref::<QdrantError>(), Some(QdrantError::HttpStatus { operation: "create collection", status: actual, .. }) if actual.as_u16() == status)
        );
    }
}

#[test]
fn collection_point_count_reads_collection_info() {
    let (base_url, request_handle) = spawn_qdrant_response(
        200,
        json!({"result": {"points_count": 3, "vectors_count": 9}}),
    );
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };

    let count = collection_point_count(&config, "gwiki_project_project-1")
        .expect("collection count")
        .expect("points count");
    let request = request_handle.join().expect("request thread").unwrap();

    assert_eq!(count, 3);
    assert!(request.starts_with("GET /collections/gwiki_project_project-1 HTTP/1.1"));

    assert_eq!(
        parse_collection_point_count(&json!({"result": {"vectors_count": 4}})),
        Some(4)
    );
    assert_eq!(
        parse_collection_point_count(&json!({"result": {"points_count": "unknown"}})),
        None
    );
}

#[test]
fn collection_listing_is_sorted_and_deduplicated() {
    let (base_url, request_handle) = spawn_qdrant_response(
        200,
        json!({
            "result": {
                "collections": [
                    {"name": "gwiki_topic_rust"},
                    {"name": "gwiki_project_abc"},
                    {"name": "gwiki_project_abc"}
                ]
            }
        }),
    );
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };

    let collections = list_collections(&config).expect("collection listing");
    let request = request_handle.join().expect("request thread").unwrap();

    assert_eq!(
        collections,
        vec![
            "gwiki_project_abc".to_string(),
            "gwiki_topic_rust".to_string()
        ]
    );
    assert!(request.starts_with("GET /collections HTTP/1.1"));
}

#[test]
fn alias_operations_round_trip() {
    let changed = json!({"result": true, "status": "ok"});
    let (base_url, requests) = spawn_qdrant_responses(vec![
        (200, changed.clone()),
        (
            200,
            json!({"result": {"aliases": [{
                "alias_name": "memories", "collection_name": "memories@1024-cafe4080"
            }]}, "status": "ok"}),
        ),
        (200, changed),
        (200, json!({"result": {"aliases": []}, "status": "ok"})),
        (
            404,
            json!({"status": {"error": "collection does not exist"}}),
        ),
    ]);
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };
    let create = AliasAction::Create {
        alias_name: "memories",
        collection_name: "memories@1024-cafe4080",
    };
    update_aliases(&config, &[create]).expect("create the alias");
    let aliases = list_aliases(&config).expect("list the alias");
    assert_eq!(aliases.len(), 1);
    assert_eq!(aliases["memories"], "memories@1024-cafe4080");
    update_aliases(
        &config,
        &[AliasAction::Delete {
            alias_name: "memories",
        }],
    )
    .expect("delete the alias");
    assert!(list_aliases(&config).unwrap().is_empty());
    let error = update_aliases(&config, &[create]).expect_err("missing target");
    assert!(matches!(
        error.downcast_ref::<QdrantError>(),
        Some(QdrantError::HttpStatus {
            status: StatusCode::NOT_FOUND,
            ..
        })
    ));
    let requests = requests.join().expect("request thread").unwrap();
    assert_eq!(requests.len(), 5);
    for (index, request) in requests.iter().enumerate() {
        let expected = if index == 1 || index == 3 {
            "GET /aliases HTTP/1.1"
        } else {
            "POST /collections/aliases HTTP/1.1"
        };
        assert!(request.starts_with(expected), "{request}");
    }
}

#[test]
fn alias_flip_is_one_request_and_uses_existing_transport() {
    let (base_url, requests) =
        spawn_qdrant_responses(vec![(200, json!({"result": true, "status": "ok"}))]);
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: Some("fixture-alias-key".into()),
    };
    update_aliases(
        &config,
        &[
            AliasAction::Delete {
                alias_name: "memories",
            },
            AliasAction::Create {
                alias_name: "memories",
                collection_name: "memories@1024-cafe4080",
            },
            AliasAction::Delete {
                alias_name: "tool_embeddings",
            },
            AliasAction::Create {
                alias_name: "tool_embeddings",
                collection_name: "tool_embeddings@1024-cafe4080",
            },
        ],
    )
    .expect("apply the complete alias flip");
    let requests = requests.join().expect("request thread").unwrap();
    assert_eq!(requests.len(), 1);
    let (headers, body) = requests[0].split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("POST /collections/aliases HTTP/1.1"));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("api-key: fixture-alias-key")
    );
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({"actions": [
            {"delete_alias": {"alias_name": "memories"}},
            {"create_alias": {"alias_name": "memories", "collection_name": "memories@1024-cafe4080"}},
            {"delete_alias": {"alias_name": "tool_embeddings"}},
            {"create_alias": {"alias_name": "tool_embeddings", "collection_name": "tool_embeddings@1024-cafe4080"}}
        ]})
    );
}

#[test]
fn collection_listing_rejects_missing_collections_field() {
    let (base_url, request_handle) =
        spawn_qdrant_response(200, json!({"result": {"status": "ok"}}));
    let config = QdrantConfig {
        url: Some(base_url),
        api_key: None,
    };

    let error = list_collections(&config).expect_err("malformed collection listing");
    let request = request_handle.join().expect("request thread").unwrap();

    assert!(
        error
            .to_string()
            .contains("missing the result.collections array")
    );
    assert!(request.starts_with("GET /collections HTTP/1.1"));
}

#[test]
fn display_url_never_prints_userinfo_query_or_fragment() {
    let inputs = [
        "http://u:pa?ss@q:6333/",
        "http://u:pa#ss@q:6333/",
        "http://u:sentinel-pass-91ab@q:6333/x?k=sentinel-query-3d",
    ];
    let shown: Vec<String> = inputs.iter().map(|url| display_url(url)).collect();
    let leaks: Vec<&String> = shown
        .iter()
        .filter(|text| {
            ["pa", "ss@", "sentinel-pass-91ab", "sentinel-query-3d"]
                .iter()
                .any(|part| text.contains(part))
        })
        .collect();

    assert!(
        leaks.is_empty(),
        "a shown URL holds part of the userinfo, query or fragment: {leaks:?}"
    );
    assert_eq!(
        shown[2], "http://q:6333/x",
        "a parsable URL keeps its scheme, host, port and path"
    );
}

#[test]
fn healthz_does_not_follow_redirects() {
    let second = TcpListener::bind("127.0.0.1:0").expect("bind the redirect target");
    let target = format!(
        "http://{}/healthz",
        second.local_addr().expect("local addr")
    );
    let (base, first) = serve_statuses(vec![(302, Some(target))]);

    let status = healthz(&format!("{base}/"), Duration::from_secs(5)).map(|s| s.as_u16());

    assert_eq!(
        status.ok(),
        Some(302),
        "the redirect is returned, not followed"
    );
    second.set_nonblocking(true).expect("nonblocking");
    assert!(
        matches!(second.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
        "the redirect target saw no request"
    );
    let requests = first.join().expect("join the first listener");
    assert_eq!(requests.len(), 1, "one request reached the first listener");
}

/// reqwest keeps a custom header such as `api-key` on a redirect to another origin. Python never
/// follows one: qdrant_client 1.19.0 builds plain httpx clients (`http/api_client.py:74,161`),
/// and httpx 0.28.1 defaults `follow_redirects` to false (`_client.py:654,1367`).
#[test]
fn requests_with_the_api_key_do_not_follow_redirects() {
    const KEY_HEADER: &str = "api-key: synthetic-qdrant-key";
    type Call = fn(&QdrantConfig) -> anyhow::Result<()>;
    let calls: [(&str, Call); 5] = [
        ("list collections", |config| {
            list_collections(config).map(drop)
        }),
        ("list aliases", |config| list_aliases(config).map(drop)),
        ("update aliases", |config| {
            update_aliases(
                config,
                &[AliasAction::Delete {
                    alias_name: "memories",
                }],
            )
        }),
        ("search", |config| {
            let request = SearchRequest {
                vector: vec![0.25],
                limit: 1,
                filter: None,
            };
            search(config, "memories", request).map(drop)
        }),
        ("upsert", |config| {
            let point = UpsertRequest {
                id: "point-1".to_string(),
                vector: vec![0.25],
                payload: Map::new(),
            };
            upsert(config, "memories", vec![point]).map(drop)
        }),
    ];

    let observed = calls.map(|(name, call)| {
        let (port, redirected) = recording_listener();
        // 307 keeps the method and the body, so every call could be replayed in full.
        let target = format!("http://127.0.0.1:{port}/redirected");
        let (base, first) = serve_statuses(vec![(307, Some(target))]);
        let config = QdrantConfig {
            url: Some(base),
            api_key: Some("synthetic-qdrant-key".to_string()),
        };

        let refused = call(&config).is_err_and(|error| {
            matches!(
                error.downcast_ref::<QdrantError>(),
                Some(QdrantError::HttpStatus { status, .. })
                    if *status == StatusCode::TEMPORARY_REDIRECT
            )
        });

        let first = first.join().expect("join the first listener");
        let sent_key = first.len() == 1 && first[0].contains(KEY_HEADER);
        let redirected = recorded(&redirected);
        let leaked_key = redirected
            .iter()
            .any(|request| request.contains(KEY_HEADER));
        (name, sent_key, redirected.len(), leaked_key, refused)
    });

    assert_eq!(
        observed,
        calls.map(|(name, _)| (name, true, 0, false, true)),
        "(call, key sent to Qdrant, redirected requests, key sent to the target, 307 returned)"
    );
}

#[test]
fn healthz_returns_the_status() {
    let (base, server) = serve_statuses(vec![(200, None), (503, None)]);
    let url = format!("{base}/");

    let statuses = [
        healthz(&url, Duration::from_secs(5))
            .map(|s| s.as_u16())
            .ok(),
        healthz(&url, Duration::from_secs(5))
            .map(|s| s.as_u16())
            .ok(),
    ];

    assert_eq!(statuses, [Some(200), Some(503)], "each status is returned");
    let requests = server.join().expect("join the listener");
    assert_eq!(requests.len(), 2, "two requests reached the listener");
    for request in &requests {
        assert!(
            request.starts_with("GET /healthz HTTP/1.1\r\n"),
            "the request path is /healthz: {request}"
        );
    }
}

#[test]
fn healthz_strips_every_trailing_slash_before_joining_the_path() {
    let (base, server) = serve_statuses(vec![(200, None), (200, None)]);

    for url in [format!("{base}/a//"), format!("{base}///")] {
        let status = healthz(&url, Duration::from_secs(5)).map(|s| s.as_u16());
        assert_eq!(status.ok(), Some(200), "{url} answered");
    }

    let requests = server.join().expect("join the listener");
    let lines: Vec<&str> = requests
        .iter()
        .map(|request| request.lines().next().unwrap_or_default())
        .collect();
    assert_eq!(
        lines,
        ["GET /a/healthz HTTP/1.1", "GET /healthz HTTP/1.1"],
        "every trailing slash is removed before healthz is joined"
    );
}

/// The proxy variables are set only in a child run of this one test: set in this process, they
/// would send every concurrent test's HTTP client through the recording proxy.
#[test]
fn healthz_bypasses_the_environment_proxy_only_for_a_credential_bearing_http_url() {
    const CHILD: &str = "GOBBY_TEST_QDRANT_PROXY_CHILD_ORIGIN_PORT";
    const PROXY_VARS: [&str; 9] = [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "REQUEST_METHOD",
    ];
    if let Some(origin_port) = std::env::var_os(CHILD) {
        let origin_port = origin_port.to_string_lossy();
        let urls = [
            format!("http://sentinel-user:sentinel-pass-91ab@127.0.0.1:{origin_port}/"),
            format!("http://127.0.0.1:{origin_port}/?k=sentinel-query-3d"),
            format!("http://127.0.0.1:{origin_port}/"),
        ];
        let answered = urls
            .iter()
            .all(|url| healthz(url, Duration::from_secs(5)).is_ok_and(|s| s.as_u16() == 200));
        std::process::exit(if answered { 0 } else { 3 });
    }
    let (origin_port, origin) = recording_listener();
    let (proxy_port, proxy) = recording_listener();
    let proxy_url = format!("http://127.0.0.1:{proxy_port}");
    let status = std::env::current_exe().and_then(|exe| {
        let mut child = std::process::Command::new(exe);
        for name in PROXY_VARS {
            child.env_remove(name);
        }
        child
            .args([
                "--exact",
                "qdrant::tests::healthz_bypasses_the_environment_proxy_only_for_a_credential_bearing_http_url",
                "--nocapture",
            ])
            .env("HTTP_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env(CHILD, origin_port.to_string())
            .status()
    });
    let origin_requests = recorded(&origin);
    let proxy_requests = recorded(&proxy);

    assert!(
        status.is_ok_and(|status| status.success()),
        "each probe in the child answers 200"
    );
    assert_eq!(
        origin_requests.len(),
        2,
        "the credential-bearing URLs went to the origin directly: {origin_requests:?}"
    );
    assert!(
        origin_requests[0].starts_with("GET /healthz HTTP/1.1\r\n")
            && origin_requests[0]
                .to_ascii_lowercase()
                .contains("\r\nauthorization: basic "),
        "the userinfo URL reached the origin with its Authorization header: {}",
        origin_requests[0]
    );
    assert!(
        origin_requests[1].starts_with("GET /healthz?k=sentinel-query-3d HTTP/1.1\r\n"),
        "the query is kept apart from the path: {}",
        origin_requests[1]
    );
    assert_eq!(
        proxy_requests.len(),
        1,
        "only the credential-free URL went through the proxy: {proxy_requests:?}"
    );
    assert!(
        proxy_requests[0].starts_with(&format!(
            "GET http://127.0.0.1:{origin_port}/healthz HTTP/1.1\r\n"
        )),
        "the proxy got the credential-free request: {}",
        proxy_requests[0]
    );
    for request in &proxy_requests {
        let lower = request.to_ascii_lowercase();
        assert!(
            !request.contains("sentinel-user")
                && !request.contains("sentinel-pass-91ab")
                && !request.contains("sentinel-query-3d")
                && !lower.contains("\r\nauthorization:"),
            "the proxy saw a credential: {request}"
        );
    }
}

/// Accepts on `listener` until `deadline`, so a test whose client never connects fails on its
/// assertion instead of hanging.
fn accept_before(
    listener: &TcpListener,
    deadline: std::time::Instant,
) -> Option<std::net::TcpStream> {
    listener.set_nonblocking(true).ok()?;
    while std::time::Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).ok()?;
                return Some(stream);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
    None
}

/// Answers one request per entry with its status and optional `Location`, each within 10 s, and
/// returns the requests it read.
fn serve_statuses(
    responses: Vec<(u16, Option<String>)>,
) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the health listener");
    let base = format!("http://{}", listener.local_addr().expect("local addr"));
    let handle = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut requests = Vec::new();
        for (status, location) in responses {
            let Some(mut stream) = accept_before(&listener, deadline) else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let Ok(request) = read_http_request(&mut stream) else {
                break;
            };
            requests.push(request);
            let location = location
                .map(|target| format!("location: {target}\r\n"))
                .unwrap_or_default();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} {}\r\n{location}content-length: 0\r\nconnection: close\r\n\r\n",
                StatusCode::from_u16(status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("OK")
            );
        }
        requests
    });
    (base, handle)
}

type Recorded = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A loopback listener that answers 200 to every request for 10 s and records each request
/// before it answers.
fn recording_listener() -> (u16, Recorded) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a recording listener");
    let port = listener.local_addr().expect("local addr").port();
    let requests = Recorded::default();
    let recorder = requests.clone();
    thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while let Some(mut stream) = accept_before(&listener, deadline) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let Ok(request) = read_http_request(&mut stream) else {
                continue;
            };
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    });
    (port, requests)
}

fn recorded(requests: &Recorded) -> Vec<String> {
    requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn spawn_qdrant_response(status: u16, body: Value) -> (String, RequestHandle) {
    spawn_json_response_with_status(status, body.to_string()).expect("spawn qdrant test server")
}

fn spawn_qdrant_responses(
    responses: Vec<(u16, Value)>,
) -> (String, thread::JoinHandle<io::Result<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind qdrant test server");
    let base_url = format!("http://{}", listener.local_addr().expect("local addr"));
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in responses {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            requests.push(read_http_request(&mut stream)?);

            let reason = StatusCode::from_u16(status)
                .ok()
                .and_then(|status| status.canonical_reason())
                .unwrap_or("OK");
            let body = body.to_string();
            write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )?;
        }
        Ok(requests)
    });

    (base_url, handle)
}
