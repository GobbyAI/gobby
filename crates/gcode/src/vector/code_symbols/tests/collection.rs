use super::*;
use serde_json::json;
use std::sync::mpsc;

#[test]
fn collection_name_is_stable() {
    assert_eq!(
        collection_name(CODE_SYMBOL_COLLECTION_PREFIX, "project-1").unwrap(),
        "code_symbols_project-1"
    );
}

#[test]
fn collection_name_rejects_invalid_custom_project_ids() {
    let error = collection_name(CODE_SYMBOL_COLLECTION_PREFIX, "bad/project")
        .expect_err("path-like custom collection should fail");

    assert!(error.to_string().contains("invalid character"));
}

#[test]
fn search_code_symbols_reports_missing_qdrant_config() {
    let request = CodeSymbolVectorSearchRequest {
        project_id: "project-1".to_string(),
        query: "run".to_string(),
        limit: 10,
        collection_prefix: CODE_SYMBOL_COLLECTION_PREFIX.to_string(),
    };

    let error = search_code_symbols(&test_context(None), &request)
        .expect_err("missing Qdrant config should be surfaced");

    assert_eq!(error, SearchError::MissingQdrantConfig);
}

#[test]
fn delete_project_collection_targets_only_project_collection() {
    let (qdrant_url, handle) = spawn_http_responses(vec![(200, json!({"result": true}))]);
    let deleted = delete_project_collection(
        &QdrantConfig {
            url: Some(qdrant_url),
            api_key: Some("qdrant-key".to_string()),
        },
        "project-1",
    )
    .expect("delete collection");
    let requests = handle.join().expect("qdrant requests");

    assert_eq!(deleted, 1);
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("DELETE /collections/code_symbols_project-1 HTTP/1.1"));
    assert!(requests[0].contains("api-key: qdrant-key"));
    assert!(!requests[0].contains("project-2"));
}

#[test]
fn blank_qdrant_url_is_missing_config() {
    let err = delete_project_collection(
        &QdrantConfig {
            url: Some(" \t ".to_string()),
            api_key: None,
        },
        "project-1",
    )
    .expect_err("blank URL should be treated as missing config");

    assert_eq!(err, VectorLifecycleError::MissingQdrantConfig);
}

#[test]
fn delete_project_collection_rejects_invalid_collection_name() {
    let err = delete_project_collection(
        &QdrantConfig {
            url: Some("http://127.0.0.1:1".to_string()),
            api_key: None,
        },
        "bad/project",
    )
    .expect_err("invalid collection should fail before delete request");

    assert!(matches!(
        err,
        VectorLifecycleError::InvalidCollectionName(_)
    ));
}

/// reqwest keeps a custom header such as `api-key` on a redirect to another origin.
/// The module functions and the lifecycle each build their own client, so both are called.
#[test]
fn requests_with_the_api_key_do_not_follow_redirects() {
    const KEY_HEADER: &str = "api-key: synthetic-qdrant-key";
    type Call = fn(&QdrantConfig) -> Result<(), VectorLifecycleError>;
    let calls: [(&str, Call); 2] = [
        ("list collections", |qdrant| {
            list_code_symbol_collections(qdrant).map(drop)
        }),
        ("lifecycle get collection", |qdrant| {
            CodeSymbolVectorLifecycle::new(
                "project-1".to_string(),
                qdrant.clone(),
                EmbeddingConfig {
                    api_base: "http://127.0.0.1:9/v1".to_string(),
                    model: "unused".to_string(),
                    api_key: None,
                    query_prefix: None,
                    timeout_seconds: 10,
                },
                CodeVectorSettings::with_vector_dim(Some(3)),
            )?
            .collection_exists()
            .map(drop)
        }),
    ];

    let observed = calls.map(|(name, call)| {
        let (target, redirected) = recording_target();
        let (url, first) = redirect_once(format!("{target}/redirected"));
        let refused = call(&QdrantConfig {
            url: Some(url),
            api_key: Some("synthetic-qdrant-key".to_string()),
        })
        .is_err_and(|error| matches!(error, VectorLifecycleError::QdrantHttp { status: 307, .. }));

        let sent_key = first
            .join()
            .expect("join the first listener")
            .contains(KEY_HEADER);
        let redirected: Vec<String> = redirected.try_iter().collect();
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

/// Answers one request with a 307 to `location` and returns that request.
fn redirect_once(location: String) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the first listener");
    listener
        .set_nonblocking(true)
        .expect("set the first listener nonblocking");
    let url = format!("http://{}", listener.local_addr().expect("local addr"));
    let handle = thread::spawn(move || {
        let mut stream =
            accept_with_timeout(&listener, Duration::from_secs(5)).expect("accept request");
        let request = read_http_request(&mut stream);
        write!(
            stream,
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .expect("write redirect");
        request
    });
    (url, handle)
}

/// Records each request before answering it, so a followed redirect is always seen.
fn recording_target() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the redirect target");
    let url = format!("http://{}", listener.local_addr().expect("local addr"));
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept redirected request");
            if sender.send(read_http_request(&mut stream)).is_err() {
                break;
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .expect("write response");
        }
    });
    (url, receiver)
}
