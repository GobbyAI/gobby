//! The declared secret places of a response, against the Python rules they port.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::secret_places::{
    Declarations, declarations, parse_declarations, placeholder, redact_except, selects_route,
    write_declared,
};

const ROUTE: &str = "POST /api/synthetic/issue";

fn synthetic() -> Declarations {
    parse_declarations(&json!({
        "RESPONSE_SECRET_FIELDS": [
            {"route": ROUTE, "pointer": "/body/proof", "kind": "synthetic_proof"},
            {"route": ROUTE, "pointer": "/body/dsn#password", "kind": "synthetic_password"},
            {"route": ROUTE, "pointer": "/body/password", "kind": "synthetic_empty"},
            {"route": ROUTE, "pointer": "/body/url", "query": "token", "kind": "synthetic_token"},
            {"route": "*", "key": "synthetic_key", "kind": "synthetic_key"},
            {"route": "POST /api/synthetic/approve/{token}", "pointer": "/body/token", "kind": "synthetic_t"}
        ],
        "CONFINED_FIELDS": [{"kind": "synthetic_confined", "places": ["/body/token"]}]
    }))
}

fn redacted(response: &Value, route: &str) -> Value {
    let (written, kept) = write_declared(response, route, &synthetic());
    redact_except(&written, &kept)
}

fn generated() -> String {
    format!("{}", uuid::Uuid::new_v4().simple())
}

#[test]
fn a_live_value_and_its_recorded_placeholder_meet_in_one_form() {
    let proof = generated();
    let live = json!({"body": {"proof": proof, "echo": format!("seen {proof}")}});
    let written = placeholder("synthetic_proof");
    let recorded = json!({"body": {"proof": written, "echo": format!("seen {written}")}});
    let expected = json!({"body": {
        "proof": placeholder("synthetic_proof"),
        "echo": format!("seen {}", placeholder("synthetic_proof")),
    }});
    assert_eq!(redacted(&live, ROUTE), expected);
    assert_eq!(redacted(&recorded, ROUTE), expected);
}

#[test]
fn a_placeholder_on_a_route_that_declares_none_is_name_redacted() {
    let response = json!({"body": {"proof": placeholder("synthetic_proof")}});
    assert_eq!(
        redacted(&response, "GET /api/synthetic/other"),
        json!({"body": {"proof": "@secret@"}})
    );
}

#[test]
fn an_undeclared_secret_key_holding_a_placeholder_is_name_redacted() {
    let response = json!({"body": {
        "signature": placeholder("synthetic_proof"),
        "token": format!("raw {}", placeholder("synthetic_proof")),
    }});
    assert_eq!(
        redacted(&response, ROUTE),
        json!({"body": {"signature": "@secret@", "token": "@secret@"}})
    );
}

#[test]
fn a_keyword_dsn_password_is_written_in_its_place_and_kept() {
    let password = generated();
    let response = json!({"body": {"dsn": format!("user=u password={password} dbname=d")}});
    let expected = format!(
        "user=u password={} dbname=d",
        placeholder("synthetic_password")
    );
    assert_eq!(
        redacted(&response, ROUTE),
        json!({"body": {"dsn": expected}})
    );
}

#[test]
fn a_url_dsn_password_is_decoded_written_and_kept() {
    let password = generated();
    let response = json!({"body": {"dsn": format!("postgresql://u:{password}@127.0.0.1:1/d")}});
    let expected = format!(
        "postgresql://u:{}@127.0.0.1:1/d",
        placeholder("synthetic_password")
    );
    assert_eq!(
        redacted(&response, ROUTE),
        json!({"body": {"dsn": expected}})
    );
}

#[test]
fn a_dsn_without_a_password_is_name_redacted() {
    let response = json!({"body": {"dsn": "user=u dbname=d"}});
    assert_eq!(
        redacted(&response, ROUTE),
        json!({"body": {"dsn": "@secret@"}})
    );
}

#[test]
fn an_empty_place_stays_empty_and_a_null_place_is_name_redacted() {
    assert_eq!(
        redacted(&json!({"body": {"password": ""}}), ROUTE),
        json!({"body": {"password": ""}})
    );
    assert_eq!(
        redacted(&json!({"body": {"password": null}}), ROUTE),
        json!({"body": {"password": "@secret@"}})
    );
}

#[test]
fn a_confined_place_is_kept_only_as_its_exact_placeholder() {
    let route = "GET /api/synthetic/other";
    let written = json!({"body": {"token": placeholder("synthetic_confined")}});
    assert_eq!(redacted(&written, route), written);
    let raw = json!({"body": {"token": generated()}});
    assert_eq!(
        redacted(&raw, route),
        json!({"body": {"token": "@secret@"}})
    );
}

#[test]
fn a_template_route_selects_its_field() {
    let token = generated();
    let response = json!({"body": {"token": token}});
    let (written, kept) =
        write_declared(&response, "POST /api/synthetic/approve/abc", &synthetic());
    assert_eq!(written["body"]["token"], json!(placeholder("synthetic_t")));
    assert_eq!(kept, BTreeSet::from(["/body/token".to_owned()]));
    assert!(selects_route("GET /api/x/{path:path}", "GET /api/x/a/b"));
    assert!(!selects_route("GET /api/x/{name}", "GET /api/x/a/b"));
    assert!(!selects_route("POST /api/x/{name}", "GET /api/x/a"));
    assert!(selects_route("*", ROUTE));
}

#[test]
fn the_shared_policy_declares_the_challenge_proof_place() {
    let proof = generated();
    let response = json!({"status": 200, "body": {"proof": proof}});
    let (written, kept) = write_declared(
        &response,
        "POST /api/runtime/handshake/challenge",
        declarations(),
    );
    assert_eq!(
        written["body"]["proof"],
        json!(placeholder("challenge_proof"))
    );
    assert!(kept.contains("/body/proof"), "the proof place is not kept");
}
