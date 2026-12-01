use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE};
use axum::http::{Request, StatusCode};
use gobby_core::admission::AgentClaims;
use gobby_core::break_glass;
use gobby_core::route_family::BoxFut;
use gobby_daemon::admin_lifecycle::bodies::MANAGED_ACTIVATION_REFUSED;
use gobby_daemon::admin_lifecycle::ports::ManagedVerdict;
use gobby_daemon::front_door::admission::browser::{BrowserTesting, CapabilityLiveness};
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::serve::browser_testing_for;
use gobby_daemon::startup::StartForm;
use serde_json::{Value, json};

use super::{corpus, read_value, v3_manifest};
use crate::admin_lifecycle::support::{Script, context, key, native_door, peer, ports, state};
use crate::admin_lifecycle::{AGENT, browser_cookie, read_break_glass, response_json};

mod restart;
mod shutdown;

/// Every capability live, so a minted class B cookie is decided by its route alone.
struct Live;

impl CapabilityLiveness for Live {
    fn is_live<'a>(&'a self, _claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async { true })
    }
}

/// The no-worker form's class B owner, as `serve` selects it.
fn no_worker_class_b() -> BrowserTesting {
    browser_testing_for(StartForm::NoWorker, Arc::new(Live))
}

/// A live class B cookie: minted by the native registry when it owns class B, and the
/// synthetic one, which a Python owner declines unread, otherwise.
fn live_class_b(owner: &BrowserTesting) -> String {
    match owner {
        BrowserTesting::Native { registry, .. } => format!(
            "gobby_session={}",
            registry.mint(
                "user-1",
                &AgentClaims {
                    kind: "agent_run".into(),
                    session_id: "sess-1".into(),
                    project_id: "proj-a".into(),
                    machine_id: "machine-1".into(),
                    agent_run_id: Some("run-1".into()),
                    managed_execution_id: None,
                    iat: 0,
                    exp: i64::MAX,
                },
            )
        ),
        BrowserTesting::Python => browser_cookie("live"),
    }
}

fn replay_request(
    case: &corpus::Case,
    recipe: &str,
    home: &std::path::Path,
    class_b: &BrowserTesting,
) -> Request<Body> {
    let request = case.request.as_ref().unwrap();
    let path_and_query = gobby_test_support::corpus_v2::request_target(request);
    let mut builder = Request::builder()
        .method(request["method"].as_str().unwrap())
        .uri(path_and_query);
    for (name, value) in request["headers"].as_object().unwrap() {
        builder = builder.header(name, value.as_str().unwrap());
    }
    builder = match recipe {
        "none" => builder,
        "agent_bearer" | "holder_bearer" => {
            builder.header(AUTHORIZATION, format!("Bearer {AGENT}"))
        }
        "api_key" | "operator" => builder.header(AUTHORIZATION, format!("Bearer {}", key())),
        "break_glass" => builder.header(break_glass::HEADER, read_break_glass(home)),
        "break_glass_wrong" => {
            read_break_glass(home);
            builder.header(break_glass::HEADER, "wrong")
        }
        "browser_cookie_live" => builder.header(COOKIE, live_class_b(class_b)),
        "cookie_expired" => builder.header(COOKIE, "gobby_session=expired"),
        "cookie_live" => builder.header(COOKIE, "gobby_session=live"),
        "signed_restart" | "signed_restart_bad_mac" => {
            let mac = if recipe == "signed_restart" {
                "mac".to_owned()
            } else {
                "0".repeat(64)
            };
            builder
                .header("x-gobby-signed-mac", mac)
                .header("x-gobby-signed-nonce", "nonce")
                .header("x-gobby-signed-payload", "payload")
        }
        _ => panic!("unsupported credential recipe {recipe}"),
    };
    let body = if request["body"].is_null() {
        Body::empty()
    } else {
        Body::from(serde_json::to_vec(&request["body"]).unwrap())
    };
    builder.body(body).unwrap()
}

#[tokio::test]
async fn native_admission_refusals_match_python_recordings() {
    let manifest = v3_manifest();
    let dir = manifest.parent().unwrap();
    let mut compared = 0;
    let mut failures = Vec::new();
    for case in corpus::load_manifest(&manifest).unwrap() {
        let Some(expected) = case.response.as_ref() else {
            continue;
        };
        if !case.name.starts_with("admin_admission_") || expected["status"] == 200 {
            continue;
        }
        compared += 1;
        let raw = read_value(&dir.join(format!("{}.json", case.name)));
        let recipe = raw["credential"].as_str().unwrap();
        let home = tempfile::tempdir().unwrap();
        let class_b = no_worker_class_b();
        let request = replay_request(&case, recipe, home.path(), &class_b);
        let script = Script {
            managed: Ok(ManagedVerdict::Refused {
                status: StatusCode::FORBIDDEN,
                body: json!({"detail": MANAGED_ACTIVATION_REFUSED}),
            }),
            cookie: Ok(recipe == "cookie_live"),
            ..Script::default()
        };
        let (stop, _requests) = StopControl::new();
        let mut state = state(
            peer(),
            context(
                home.path(),
                RunnerMode::Rust,
                Some(ports(Arc::new(script), stop.clone())),
            ),
        );
        state.client = client_for(StartForm::NoWorker);
        state.browser_testing = class_b;
        let response = native_door(state, FAMILIES)
            .handle(request, peer(), false)
            .await;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .map(str::to_owned);
        let body = response_json(response).await;
        assert_eq!(case.mask, json!([]), "{}", case.name);
        let observed =
            json!({"status": status, "headers": {"content-type": content_type}, "body": body});
        if &observed != expected {
            failures.push((case.name, expected.clone(), observed));
        }
        assert!(!stop.in_progress());
        assert!(!home.path().join("shutdown_source.json").exists());
    }
    assert_eq!(compared, 18);
    assert_eq!(failures, Vec::<(String, Value, Value)>::new());
}
