use super::*;

#[test]
fn urls_join_and_compare_as_httpx_does() {
    assert_eq!(
        embeddings_url("http://127.0.0.1:9/v1/"),
        "http://127.0.0.1:9/v1/embeddings"
    );
    assert_eq!(
        embeddings_url("http://h/v1?q=1#f"),
        "http://h/v1/embeddings?q=1"
    );
    let base = "http://127.0.0.1:9/v1/embeddings";
    assert_eq!(
        join(base, "/v2/x").as_deref(),
        Some("http://127.0.0.1:9/v2/x")
    );
    assert_eq!(
        join(base, "other").as_deref(),
        Some("http://127.0.0.1:9/v1/other")
    );
    assert_eq!(join(base, "//h2:8/p").as_deref(), Some("http://h2:8/p"));
    assert_eq!(join(base, "https://h3/p").as_deref(), Some("https://h3/p"));
    assert_eq!(origin("HTTP://H"), Some(("http".into(), "h".into(), 80)));
    assert!(is_https_upgrade("http://h/v1", "https://h:443/v1"));
    assert!(!is_https_upgrade("http://h:8080/v1", "https://h/v1"));
    assert!(!is_https_upgrade("http://h/v1", "https://g/v1"));
}

#[test]
fn redirect_methods_and_retry_hints_follow_the_sdk() {
    assert_eq!(
        redirect_method(&Method::POST, StatusCode::FOUND),
        Method::GET
    );
    assert_eq!(
        redirect_method(&Method::POST, StatusCode::SEE_OTHER),
        Method::GET
    );
    assert_eq!(
        redirect_method(&Method::POST, StatusCode::MOVED_PERMANENTLY),
        Method::GET
    );
    assert_eq!(
        redirect_method(&Method::POST, StatusCode::TEMPORARY_REDIRECT),
        Method::POST
    );
    assert_eq!(
        redirect_method(&Method::HEAD, StatusCode::FOUND),
        Method::HEAD
    );
    let mut headers = HeaderMap::new();
    headers.insert("retry-after-ms", HeaderValue::from_static("1500"));
    assert_eq!(retry_after(&headers), Some(1.5));
    headers.clear();
    headers.insert("retry-after", HeaderValue::from_static("61"));
    assert_eq!(retry_after(&headers), None);
    assert_eq!(
        strip_openai_prefix("OpenAI/text-embedding-3-small"),
        "text-embedding-3-small"
    );
    assert_eq!(strip_local_prefix("local:ollama/nomic"), "nomic");
    assert!(is_openai_cloud_model("openai/text-embedding-ada-002"));
    assert!(!is_openai_cloud_model("synthetic-embed"));
}
