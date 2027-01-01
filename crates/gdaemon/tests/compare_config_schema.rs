//! The config schema lists keys that only the native registry has; compare waives exactly those
//! keys on that route and nothing else.

use super::attention::{attention_state, send_attention};
use super::{
    FrontDoorState, JSON, Method, RouteBackend, RouteFamily, StatusCode, json, log_path, python,
    records, report,
};
use axum::Router;
use axum::http::Uri;
use axum::routing::get;
use gobby_daemon::front_door::waivers::WaiverManifest;
use serde_json::Value;

const SCHEMA: &str = "/api/config/schema";
const VALUES: &str = "/api/config/values";
const WAIVER: &str = "runtime.config-schema.native-only-keys";
const REGISTRY: &str = include_str!("../../gcore/assets/config/runtime_config_registry.json");

pub(super) const PROXIED_SCHEMA: &str =
    r#"{"properties":{"a.key":{"default":1},"z.key":{"default":2}},"type":"object"}"#;

/// Every public key the registry marks as having no Python answer.
fn native_only_keys() -> Vec<String> {
    let registry: Value = serde_json::from_str(REGISTRY).expect("config registry");
    registry["entries"]
        .as_array()
        .expect("registry entries")
        .iter()
        .filter(|entry| entry["rustOnly"] == true && entry["visibility"] == "public")
        .map(|entry| entry["key"].as_str().expect("registry key").to_owned())
        .collect()
}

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
            let mut schema: Value = serde_json::from_str(PROXIED_SCHEMA).expect("schema");
            let properties = &mut schema["properties"];
            let variant = uri.query();
            if variant != Some("same") {
                for key in native_only_keys() {
                    properties[key] = json!({"default": 5});
                }
            }
            match variant {
                Some("unlisted-key") => properties["y.key"] = json!({"default": 5}),
                Some("changed-key") => properties["z.key"]["default"] = json!(3),
                _ => {}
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
async fn config_schema_waives_only_its_native_only_keys() {
    let (backend, _) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) =
        attention_state(backend, home.path(), &ConfigFixture, RouteBackend::Compare);

    for target in [
        "/api/config/schema",
        "/api/config/schema?same",
        "/api/config/schema?unlisted-key",
        "/api/config/schema?changed-key",
        "/api/config/values",
    ] {
        let (status, body) = send_attention(&table, &state, Method::GET, target, b"").await;
        assert_eq!(status, StatusCode::OK, "{target}");
        assert_eq!(body.as_ref(), PROXIED_SCHEMA.as_bytes(), "{target}");
    }

    let first = native_only_keys().into_iter().min().expect("a native key");
    let first = format!("/properties/{first}");
    let rows: Vec<_> = records(home.path())
        .iter()
        .map(|row| {
            json!([
                row["path"],
                row["outcome"],
                row["detail"],
                row["waiver"]["id"]
            ])
        })
        .collect();
    assert_eq!(
        rows,
        [
            json!([SCHEMA, "waived", first, WAIVER]),
            json!([SCHEMA, "match", null, null]),
            json!([SCHEMA, "diff", first, null]),
            json!([SCHEMA, "diff", first, null]),
            json!([VALUES, "diff", first, null]),
        ]
    );

    let manifest = WaiverManifest::embedded().expect("waiver manifest");
    let summary = report(&log_path(home.path()), None, &manifest).expect("compare report");
    assert_eq!(summary.waived[WAIVER].count, 1);
}
