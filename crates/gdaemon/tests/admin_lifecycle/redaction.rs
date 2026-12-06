use axum::http::{HeaderMap, HeaderValue, Method};
use bytes::Bytes;
use gobby_daemon::admin_lifecycle::admission::Caller;
use gobby_daemon::admin_lifecycle::ports::{ManagedRequest, SignedHeaders};

const SECRETS: [&str; 8] = [
    "proof-secret",
    "glass-secret",
    "cookie-secret",
    "payload-secret",
    "nonce-secret",
    "mac-secret",
    "bearer-secret",
    "body-secret",
];

fn assert_redacted(rendered: &str) {
    for secret in SECRETS {
        assert!(
            !rendered.contains(secret),
            "Debug output carries a credential"
        );
    }
}

#[test]
fn admin_callers_render_without_their_credentials() {
    let identity = HeaderMap::from_iter([(
        "x-gobby-front-door".parse().expect("name"),
        HeaderValue::from_static("proof-secret"),
    )]);
    let callers = [
        Caller::ApiKey(identity),
        Caller::BreakGlass("glass-secret".to_owned()),
        Caller::Cookie("cookie-secret".to_owned()),
        Caller::Signed,
        Caller::Managed,
    ];
    let rendered: Vec<String> = callers.iter().map(|caller| format!("{caller:?}")).collect();
    for line in &rendered {
        assert_redacted(line);
    }
    assert_eq!(
        rendered,
        [
            "ApiKey(..)",
            "BreakGlass(..)",
            "Cookie(..)",
            "Signed",
            "Managed"
        ],
        "each caller still names its variant"
    );
}

#[test]
fn a_managed_request_renders_without_its_credentials_or_body() {
    let request = ManagedRequest {
        method: Method::POST,
        raw_path: "/api/admin/restart".to_owned(),
        raw_query: Bytes::from_static(b"intent=restart"),
        body: Bytes::from_static(b"body-secret"),
        signed: Some(SignedHeaders {
            payload: "payload-secret".to_owned(),
            nonce: "nonce-secret".to_owned(),
            mac: "mac-secret".to_owned(),
        }),
        bearer: Some("bearer-secret".to_owned()),
        identity: HeaderMap::new(),
    };
    let rendered = format!("{request:?}");
    assert_redacted(&rendered);
    assert!(
        rendered.contains("/api/admin/restart"),
        "the route stays visible"
    );
}
