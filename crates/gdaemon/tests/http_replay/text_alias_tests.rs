//! Order-preserving text aliases of CLI output, pinned against the Python normalizer
//! (`tests/contracts/test_cli_text_aliases.py`) through the shared vector file, and through a
//! replayed CLI case whose run prints its own home, daemon port and ids.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[cfg(unix)]
use super::corpus::parse_case;
use super::text_alias::{
    TextAliasError, account_uid, alias_external_argv, alias_response, alias_texts, run_text,
    with_run_database,
};
#[cfg(unix)]
use super::{
    PROBE_RUN_DATABASE_URL, Replay, Transports, classify, no_waivers, observe, open_window, v3_case,
};
use super::{contracts_dir, read_value};

/// The number of vectors in `cli_text_alias_vectors.json`.
const VECTOR_COUNT: usize = 20;

/// A loopback daemon URL away from the operator's ports. The probe never dials it.
#[cfg(unix)]
const TARGET_URL: &str = "http://127.0.0.1:39118";

fn texts(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(|text| text.as_str().expect("a vector text is a string").to_owned())
        .collect()
}

#[test]
fn text_alias_vectors_replay_through_text_alias_rs() {
    let file = read_value(&contracts_dir().join("cli_text_alias_vectors.json"));
    let vectors = file["vectors"].as_array().expect("vectors");
    assert_eq!(
        vectors.len(),
        VECTOR_COUNT,
        "the vector file has 20 vectors"
    );
    for vector in vectors {
        let id = vector["id"].as_str().unwrap_or("vector");
        let run = run_text(&vector["roots"], &vector["ports"]);
        match vector["expect"].as_str() {
            Some("pass") => {
                let run = run.unwrap_or_else(|error| panic!("{id}: {error}"));
                let aliased = alias_texts(&texts(&vector["texts"]), &run);
                assert_eq!(aliased, texts(&vector["aliased"]), "{id}");
            }
            Some("fail") => {
                let error = run.expect_err(&format!("{id} must be refused"));
                let expected = vector["error"]
                    .as_str()
                    .expect("fail vectors name an error");
                assert!(
                    error.to_string().contains(expected),
                    "{id}: {error} lacks {expected:?}"
                );
            }
            other => panic!("{id}: unknown expect {other:?}"),
        }
    }
}

#[test]
fn token_vectors_alias_each_printed_token_by_first_appearance() {
    let file = read_value(&contracts_dir().join("cli_text_alias_vectors.json"));
    let vectors = file["token_vectors"].as_array().expect("token_vectors");
    assert!(!vectors.is_empty(), "the vector file has no token vectors");
    for vector in vectors {
        let id = vector["id"].as_str().unwrap_or("vector");
        let run = run_text(&vector["roots"], &vector["ports"])
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        let aliased = alias_texts(&texts(&vector["texts"]), &run);
        assert_eq!(aliased, texts(&vector["aliased"]), "{id}");
    }
}

#[test]
fn a_token_run_beside_an_earlier_alias_is_bounded_by_the_printed_text() {
    let file = read_value(&contracts_dir().join("cli_text_alias_vectors.json"));
    let vectors = file["token_boundary_vectors"]
        .as_array()
        .expect("token_boundary_vectors");
    assert!(
        !vectors.is_empty(),
        "the vector file has no token boundary vectors"
    );
    for vector in vectors {
        let id = vector["id"].as_str().unwrap_or("vector");
        let run = run_text(&vector["roots"], &vector["ports"])
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        let aliased = alias_texts(&texts(&vector["texts"]), &run);
        assert_eq!(aliased, texts(&vector["aliased"]), "{id}");
    }
}

#[test]
fn run_database_vectors_alias_the_run_database_and_hub_user_as_whole_words() {
    let file = read_value(&contracts_dir().join("cli_text_alias_vectors.json"));
    let vectors = file["run_database_vectors"]
        .as_array()
        .expect("run_database_vectors");
    assert!(
        !vectors.is_empty(),
        "the vector file has no run database vectors"
    );
    for vector in vectors {
        let id = vector["id"].as_str().unwrap_or("vector");
        let url = vector["database_url"]
            .as_str()
            .expect("a run database vector names its database_url");
        let run = run_text(&vector["roots"], &vector["ports"])
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        let run = with_run_database(run, url);
        match vector["expect"].as_str() {
            Some("pass") => {
                let run = run.unwrap_or_else(|error| panic!("{id}: {error}"));
                let aliased = alias_texts(&texts(&vector["texts"]), &run);
                assert_eq!(aliased, texts(&vector["aliased"]), "{id}");
            }
            Some("fail") => {
                let expected = vector["error"]
                    .as_str()
                    .expect("fail vectors name an error");
                let Err(error) = run else {
                    panic!("{id} must be refused with {expected:?}");
                };
                let message = error.to_string();
                assert!(
                    message.contains(expected),
                    "{id}: {message} lacks {expected:?}"
                );
                assert!(!message.contains(url), "{id}: the error echoes its URL");
            }
            other => panic!("{id}: unknown expect {other:?}"),
        }
    }
}

#[test]
fn response_time_vectors_mask_each_printed_duration_and_nothing_else() {
    let file = read_value(&contracts_dir().join("cli_text_alias_vectors.json"));
    let vectors = file["response_time_vectors"]
        .as_array()
        .expect("response_time_vectors");
    assert!(
        !vectors.is_empty(),
        "the vector file has no response time vectors"
    );
    for vector in vectors {
        let id = vector["id"].as_str().unwrap_or("vector");
        let run = run_text(&vector["roots"], &vector["ports"])
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        let aliased = alias_texts(&texts(&vector["texts"]), &run);
        assert_eq!(aliased, texts(&vector["aliased"]), "{id}");
    }
}

#[test]
fn pack_size_vectors_alias_only_the_run_specific_file_and_its_total() {
    let file = read_value(&contracts_dir().join("cli_pack_size_vectors.json"));
    let vectors = file.as_array().expect("pack size vectors");
    assert!(
        !vectors.is_empty(),
        "the vector file has no pack size vectors"
    );
    let actual: Vec<Value> = vectors
        .iter()
        .map(|vector| {
            let run = run_text(&vector["roots"], &vector["ports"]).expect("run text");
            alias_response(&serde_json::json!({"stdout": vector["stdout"]}), &run)["stdout"].clone()
        })
        .collect();
    let expected: Vec<Value> = vectors
        .iter()
        .map(|vector| vector["aliased"].clone())
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn external_argv_vectors_alias_roots_ports_ids_and_the_account_uid_domain() {
    let file = read_value(&contracts_dir().join("cli_text_alias_vectors.json"));
    let vectors = file["external_argv_vectors"]
        .as_array()
        .expect("external_argv_vectors");
    let mut passed = 0;
    for vector in vectors.iter().filter(|vector| vector["expect"] == "pass") {
        let id = vector["id"].as_str().unwrap_or("vector");
        let uid =
            account_uid(&vector["account_uid"]).unwrap_or_else(|error| panic!("{id}: {error}"));
        let run = run_text(&vector["roots"], &vector["ports"])
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        let calls = vector["calls"].as_array().expect("a vector's calls");
        let aliased = alias_external_argv(calls, &run, uid);
        assert_eq!(Value::Array(aliased), vector["aliased"], "{id}");
        passed += 1;
    }
    assert!(
        passed > 0,
        "the vector file has no external argv pass vectors"
    );
}

#[test]
fn an_external_argv_vector_refuses_an_account_uid_that_is_not_a_uid() {
    let file = read_value(&contracts_dir().join("cli_text_alias_vectors.json"));
    let vectors = file["external_argv_vectors"]
        .as_array()
        .expect("external_argv_vectors");
    let failing: Vec<&Value> = vectors
        .iter()
        .filter(|vector| vector["expect"] == "fail")
        .collect();
    assert!(
        !failing.is_empty(),
        "the vector file has no external argv fail vectors"
    );
    for vector in failing {
        let id = vector["id"].as_str().unwrap_or("vector");
        let error = vector["error"].as_str().expect("a fail vector's error");
        assert_eq!(
            account_uid(&vector["account_uid"]),
            Err(TextAliasError(error.to_owned())),
            "{id}: the account uid {} is not refused with the vector's error",
            vector["account_uid"]
        );
    }
}

#[test]
fn a_cli_response_aliases_stdout_then_stderr_as_one_unit_and_keeps_its_exit() {
    let run = run_text(
        &json!({"home": "/tmp/gobby-cli-7f3a/home"}),
        &json!({"daemon": 61234}),
    )
    .expect("the declarations are valid");
    let response = json!({
        "exit": 2,
        "stdout": "created 11111111-1111-4111-8111-111111111111 in /tmp/gobby-cli-7f3a/home/files\n",
        "stderr": "warning: 22222222-2222-4222-8222-222222222222 and \
                   11111111-1111-4111-8111-111111111111 on 127.0.0.1:61234\n",
    });
    assert_eq!(
        alias_response(&response, &run),
        json!({
            "exit": 2,
            "stdout": "created @uuid:1@ in @root:home@/files\n",
            "stderr": "warning: @uuid:2@ and @uuid:1@ on 127.0.0.1:@port:daemon@\n",
        })
    );
}

/// Writes an executable `gobby` stand-in under `dir` that prints its home, its daemon URL and a
/// fixed id on stdout, and the id again on stderr, using shell builtins only.
#[cfg(unix)]
fn run_text_probe(dir: &Path) -> PathBuf {
    let path = dir.join("gobby-run-text-probe");
    std::fs::write(
        &path,
        concat!(
            "#!/bin/sh\n",
            "printf 'home=%s\\n' \"$HOME\"\n",
            "printf 'url=%s\\n' \"$GOBBY_DAEMON_URL\"\n",
            "printf 'id=11111111-1111-4111-8111-111111111111\\n'\n",
            "printf 'again=11111111-1111-4111-8111-111111111111\\n' >&2\n",
        ),
    )
    .expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

#[tokio::test]
#[cfg(unix)]
async fn a_replayed_cli_case_matches_a_recording_whose_home_daemon_port_and_ids_are_aliased() {
    let (mut value, _) = v3_case("cli_schema_help.json");
    value["response"] = json!({
        "exit": 0,
        "stdout": "home=@root:home@\nurl=http://127.0.0.1:@port:daemon@\nid=@uuid:1@\n",
        "stderr": "again=@uuid:1@\n",
    });
    let case = parse_case(&value).expect("the aliased cli case loads");
    let dir = tempfile::tempdir().expect("probe dir");
    let mut transports = Transports::recorded();
    transports.gobby = run_text_probe(dir.path());
    transports.cli_daemon_url = Some(TARGET_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(&case, home.path(), &window, &transports)
        .await
        .expect("observe");
    let replay = classify(&case, &no_waivers(), &observed, &window);
    assert!(
        matches!(replay, Ok(Replay::Match)),
        "the replayed run's home, daemon port and ids are not aliased before the comparison: \
         {replay:?}\nobserved: {}",
        observed.response
    );
}
