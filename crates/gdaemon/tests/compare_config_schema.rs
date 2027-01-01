//! The config schema lists one key that only the native registry has; compare waives that key
//! on that route and nothing else.

use super::attention::{attention_state, send_attention};
use super::{
    FrontDoorState, JSON, Method, RouteBackend, RouteFamily, StatusCode, json, log_path, python,
    records, report,
};
use axum::Router;
use axum::http::Uri;
use axum::routing::get;
use gobby_daemon::front_door::waivers::WaiverManifest;

const SCHEMA: &str = "/api/config/schema";
const VALUES: &str = "/api/config/values";
const WAIVER: &str = "runtime.config-schema.node-release-manifest-max-bytes";

pub(super) const PROXIED_SCHEMA: &str =
    r#"{"properties":{"a.key":{"default":1},"z.key":{"default":2}},"type":"object"}"#;

struct ConfigFixture;

impl RouteFamily<FrontDoorState> for ConfigFixture {
    fn name(&self) -> &'static str {
        "runtime"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/config"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let answer = get(|uri: Uri| async move {
            let mut schema: serde_json::Value =
                serde_json::from_str(PROXIED_SCHEMA).expect("schema");
            let native_only = json!({"default": 1_048_576});
            let properties = &mut schema["properties"];
            match uri.query() {
                Some("same") => {}
                Some("other-key") => properties["gobby-daemon.other"] = native_only,
                Some("changed-too") => {
                    properties["gobby-daemon.node_release_manifest_max_bytes"] = native_only;
                    properties["z.key"]["default"] = json!(3);
                }
                _ => properties["gobby-daemon.node_release_manifest_max_bytes"] = native_only,
            }
            (
                [(axum::http::header::CONTENT_TYPE, JSON)],
                schema.to_string(),
            )
        });
        Router::new()
            .route(SCHEMA, answer.clone())
            .route(VALUES, answer)
    }
}

#[tokio::test]
async fn config_schema_waives_only_its_native_only_key() {
    let (backend, _) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) =
        attention_state(backend, home.path(), &ConfigFixture, RouteBackend::Compare);

    for target in [
        "/api/config/schema",
        "/api/config/schema?same",
        "/api/config/schema?other-key",
        "/api/config/schema?changed-too",
        "/api/config/values",
    ] {
        let (status, body) = send_attention(&table, &state, Method::GET, target, b"").await;
        assert_eq!(status, StatusCode::OK, "{target}");
        assert_eq!(body.as_ref(), PROXIED_SCHEMA.as_bytes(), "{target}");
    }

    let key = "/properties/gobby-daemon.node_release_manifest_max_bytes";
    let rows: Vec<_> = records(home.path())
        .iter()
        .map(|row| json!([row["path"], row["outcome"], row["detail"], row["waiver"]["id"]]))
        .collect();
    assert_eq!(
        rows,
        [
            json!([SCHEMA, "waived", key, WAIVER]),
            json!([SCHEMA, "match", null, null]),
            json!([SCHEMA, "diff", "/properties/gobby-daemon.other", null]),
            json!([SCHEMA, "diff", key, null]),
            json!([VALUES, "diff", key, null]),
        ]
    );

    let manifest = WaiverManifest::embedded().expect("waiver manifest");
    let summary = report(&log_path(home.path()), None, &manifest).expect("compare report");
    assert_eq!(summary.waived[WAIVER].count, 1);
}
