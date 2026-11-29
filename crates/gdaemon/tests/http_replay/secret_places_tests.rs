//! The declared secret places of a response, against the Python rules they port.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::secret_places::{
    ConfinedMismatch, Declarations, declarations, dsn_password, parse_declarations, placeholder,
    redact_except, selects_route, write_confined, write_declared,
};

const ROUTE: &str = "POST /api/synthetic/issue";
const CONFINED_KIND: &str = "synthetic_confined";
const CONFINED_PLACE: &str = "/body/grant/token";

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
        "CONFINED_FIELDS": [{"kind": CONFINED_KIND, "places": [CONFINED_PLACE]}]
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
fn a_confined_place_holding_its_exact_placeholder_is_kept() {
    let route = "GET /api/synthetic/other";
    let written = json!({"body": {"grant": {"token": placeholder(CONFINED_KIND)}}});
    assert_eq!(redacted(&written, route), written);
}

#[test]
fn a_confined_place_holding_a_held_value_is_written_as_its_placeholder() {
    let token = generated();
    let held = [(CONFINED_KIND.to_owned(), token.clone())];
    let raw = json!({"body": {"grant": {"token": token}, "id": "kept"}});
    let expected = json!({"body": {"grant": {"token": placeholder(CONFINED_KIND)}, "id": "kept"}});
    let confined = write_confined(&raw, &synthetic(), &held);
    assert_eq!(
        confined.as_ref(),
        Ok(&expected),
        "a held value at a confined place is not written as its placeholder"
    );
    let compared = redacted(&confined.unwrap_or_default(), "GET /api/synthetic/other");
    assert_eq!(
        compared, expected,
        "a written confined place is not kept from name redaction"
    );
}

#[test]
fn a_confined_place_holding_an_unheld_value_is_refused() {
    let held = [(CONFINED_KIND.to_owned(), generated())];
    let refusal = Err(ConfinedMismatch {
        kind: CONFINED_KIND.to_owned(),
        place: CONFINED_PLACE.to_owned(),
    });
    let other = json!({"body": {"grant": {"token": generated()}}});
    assert_eq!(
        write_confined(&other, &synthetic(), &held),
        refusal,
        "a confined place holding an unheld value is not refused"
    );
    let elsewhere = [("synthetic_other".to_owned(), generated())];
    let other_kind = json!({"body": {"grant": {"token": elsewhere[0].1.clone()}}});
    assert_eq!(
        write_confined(&other_kind, &synthetic(), &elsewhere),
        refusal,
        "a value held for another kind is admitted at a confined place"
    );
    let number = json!({"body": {"grant": {"token": 7}}});
    assert_eq!(
        write_confined(&number, &synthetic(), &held),
        refusal,
        "a non-string value at a confined place is not refused"
    );
    for blank in [
        json!({"body": {"grant": {"token": ""}}}),
        json!({"body": {"grant": {"token": null}}}),
        json!({"body": {}}),
    ] {
        assert_eq!(
            write_confined(&blank, &synthetic(), &held),
            Ok(blank.clone()),
            "an empty, null or absent confined place is rewritten"
        );
    }
}

#[test]
fn a_keyword_dsn_password_is_read_as_libpq_reads_it() {
    let (a, b, c) = (generated(), generated(), generated());
    let read = [
        (
            format!("user=u password='{a}{b}' dbname=d"),
            format!("{a}{b}"),
        ),
        (
            format!("user=u password='{a} {b}' dbname=d"),
            format!("{a} {b}"),
        ),
        (
            format!(r"user=u password='{a}\'{b}\\{c} {a}' dbname=d"),
            format!(r"{a}'{b}\{c} {a}"),
        ),
        (
            format!(r"user=u password={a}\ {b}\\{c} dbname=d"),
            format!(r"{a} {b}\{c}"),
        ),
        (
            format!("user=u password = '{a} {b}' dbname=d"),
            format!("{a} {b}"),
        ),
        (format!("user=u password={a} dbname=d"), a.clone()),
    ];
    for (index, (dsn, password)) in read.iter().enumerate() {
        assert_eq!(
            dsn_password(dsn).as_deref(),
            Some(password.as_str()),
            "keyword DSN form {index} is not read as libpq reads it"
        );
    }
    assert_eq!(
        dsn_password("user=u password='' dbname=d"),
        None,
        "an empty quoted password is read as a password"
    );
}

#[test]
fn a_quoted_or_escaped_keyword_password_is_written_whole() {
    let (a, b, c) = (generated(), generated(), generated());
    let written = placeholder("synthetic_password");
    let cases = [
        (
            format!("user=u password='{a} {b}' dbname=d"),
            format!("user=u password='{written}' dbname=d"),
        ),
        (
            format!(r"user=u password='{a} \'{b}\\{c}' dbname=d"),
            format!("user=u password='{written}' dbname=d"),
        ),
        (
            format!(r"user=u password={a}\ {b}\\{c} dbname=d"),
            format!("user=u password={written} dbname=d"),
        ),
    ];
    for (index, (dsn, expected)) in cases.iter().enumerate() {
        let compared = redacted(&json!({"body": {"dsn": dsn}}), ROUTE);
        let text = compared["body"]["dsn"].as_str().unwrap_or_default();
        for chunk in [&a, &b, &c] {
            assert!(
                !text.contains(chunk.as_str()),
                "keyword DSN form {index} leaves a fragment of the raw password"
            );
        }
        assert_eq!(
            compared,
            json!({"body": {"dsn": expected}}),
            "keyword DSN form {index} is not written as one placeholder"
        );
    }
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

/// The DSN vectors both engines read (`tests/contracts/dsn_password_vectors.json`), each
/// `{a}`, `{b}` and `{c}` filled with a value generated for this run.
fn dsn_vectors() -> Vec<(String, String, Option<String>)> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/dsn_password_vectors.json");
    let file: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read DSN vectors")).expect("json");
    let tokens = [
        ("{a}", generated()),
        ("{b}", generated()),
        ("{c}", generated()),
    ];
    let fill = |template: &str| {
        tokens
            .iter()
            .fold(template.to_owned(), |text, (name, token)| {
                text.replace(name, token)
            })
    };
    file["vectors"]
        .as_array()
        .expect("vectors")
        .iter()
        .map(|vector| {
            (
                vector["id"].as_str().expect("id").to_owned(),
                fill(vector["dsn"].as_str().expect("dsn")),
                vector["password"].as_str().map(fill),
            )
        })
        .collect()
}

#[test]
fn a_dsn_is_read_in_uri_form_only_behind_a_postgresql_scheme() {
    for (id, dsn, password) in dsn_vectors() {
        assert_eq!(
            dsn_password(&dsn),
            password,
            "{id}: the DSN password is not read as libpq reads it"
        );
    }
}

#[test]
fn an_echo_of_a_dsn_password_is_redacted() {
    let written = placeholder("synthetic_password");
    for (id, dsn, password) in dsn_vectors() {
        let Some(password) = password else {
            continue;
        };
        let response = json!({"body": {"dsn": dsn, "echo": format!("seen {password}")}});
        let compared = redacted(&response, ROUTE);
        assert_eq!(
            compared["body"]["echo"],
            json!(format!("seen {written}")),
            "{id}: an echo of the DSN password is not redacted"
        );
        assert_eq!(
            dsn_password(compared["body"]["dsn"].as_str().unwrap_or_default()),
            Some(written.clone()),
            "{id}: the DSN password is not written as its placeholder"
        );
    }
}
