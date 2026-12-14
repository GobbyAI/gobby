use axum::body::to_bytes;

use super::*;

struct NoAddresses;

impl Resolver for NoAddresses {
    fn resolve<'a>(&'a self, _host: &'a str, _port: u16) -> Resolution<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[test]
fn test_webhook_distinguishes_rejected_url_from_unresolved_host() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        for (url, error) in [
            ("relative/path", "Webhook test failed"),
            ("https://webhook.invalid/hook", "Request failed"),
        ] {
            let endpoint: Endpoint =
                serde_json::from_value(json!({"name": "webhook", "url": url})).expect("endpoint");
            let response = send(&endpoint, &json!({}), &NoAddresses).await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), 1024).await.expect("body");
            let body: Value = serde_json::from_slice(&bytes).expect("JSON response");
            assert_eq!(body, json!({"success": false, "error": error}), "{url}");
        }
    });
}
