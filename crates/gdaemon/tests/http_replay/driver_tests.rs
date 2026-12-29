//! Driver tests through `observe` and `classify`.
//!
//! Each observation runs a real transport: the CLI case runs a probe script in place of the
//! `gobby` entry point, and the WS case goes through the front door to a stub, with a hop that
//! rewrites bytes or a client that sends a frame after the reply. The transport tests assert a
//! value that only the transport can produce, so each fails if `observe` were replaced by an echo
//! of the recording: the rewritten client leg, the CLI stdout, the stub's reply, the late frame,
//! and the client frame sent after the reply, promptly or after a long silence.
//! `a_ws_client_leg_without_a_hop_is_the_invocation` is a control and passes under an echo by
//! design. The three waiver and native-extension tests call
//! `classify` alone, so they never reach `observe`. The two ranked-sequence tests cover the
//! self-replay's token expansion: a `@seq:<n>@` token comes back as the integer text `<n>`, so a
//! document-level `seq_rank` pointer replays as recorded. The large-body test sends a case through
//! `observe` to a backend that keeps what it read: the backend must read the generated text, and the
//! observed answer must hold the placeholder again. The slow late-frame test holds the hop's late
//! write for a long silence; the frame still precedes the peer's close, so it is part of the
//! observation. The observation reads to the peer's close, so neither late-frame test depends on
//! how quickly the hop's late write follows the reply. The slow surplus-client-frame test holds
//! the client's surplus frame for the same long silence after the reply; the backend's client leg
//! must still hold it, so the replay is refused. Each refusal test asserts the exact refusal
//! detail. The never-ending-leg test holds the hop's write half to the stub open after the
//! client closes, so the stub's capture never ends: the observation fails with a shape error
//! that names its bound and can never read as the refusal. The missing-entry-point test points a
//! CLI case at an absent `.venv/bin/gobby`: the replay must fail with a typed error that names
//! the case, the path and `uv sync --frozen`, never a bare I/O error; an entry point whose `#!`
//! interpreter is absent names that interpreter, a bare-name interpreter included, and the Debug
//! form the replay loops print carries the same hint. The replayed CLI sees `GOBBY_TEST_PROTECT=1`.
//! Each of these names [`PROBE_DAEMON_URL`], because a CLI case runs its entry point only against a
//! daemon its replay names.

use std::convert::Infallible;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::routes::FAMILIES;
use gobby_daemon::front_door::waivers::WaiverManifest;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;

#[cfg(unix)]
use super::PROBE_RUN_DATABASE_URL;
use super::backend::WsHop;
use super::corpus::parse_case;
use super::corpus_pilot::V3_KEY_ORDER;
use super::differential::{DifferentialError, Extras, run_leg};
use super::large_body::{LARGE_BODY_BYTES, expand, placeholder};
use super::{
    Case, DriverError, Observation, Replay, TEXT_FIN, Transports, classify, expand_token, expanded,
    frame, no_waivers, observe, open_window, v3_case,
};
use crate::common::TIMEOUT;

/// The silence the slow late-frame tests leave before the late frame: after the stub's end of
/// stream for the hop's frame, after the reply for the client's surplus frame.
const LATE_GAP: Duration = Duration::from_secs(1);

/// The shape error of a WS replay whose client leg differs from the invocation frames.
const CLIENT_LEG_REFUSAL: &str = "client leg changed the invocation frames";

/// The daemon the entry-point tests name, so their CLI case runs its entry point instead of being
/// answered from its recording. Nothing listens there, and the help case never dials it. Its port
/// is not one the probes print, so the run's port alias leaves their output alone.
#[cfg(unix)]
const PROBE_DAEMON_URL: &str = "http://127.0.0.1:9";

/// Flips the first byte of each client chunk: a rewrite that keeps the length of the bytes.
fn flip_first_byte(bytes: &mut [u8]) {
    if let Some(first) = bytes.first_mut() {
        *first ^= 0x01;
    }
}

/// An executable `gobby` stand-in whose only output is `text` and a zero exit.
#[cfg(unix)]
fn probe_script(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("gobby-probe");
    std::fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' '{text}'\n")).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

/// A recorded case cited by a synthetic waiver whose surface is `surface`, with `native` as its
/// native answer. `native_extension` cases drop their recorded `response`, as the loader requires.
fn cited(
    file: &str,
    waiver: &str,
    surface: &str,
    native: Value,
    native_extension: bool,
) -> (Case, WaiverManifest) {
    let (mut value, _) = v3_case(file);
    if native_extension {
        value
            .as_object_mut()
            .expect("case object")
            .shift_remove("response");
    }
    value["waiver"] = json!(waiver);
    value["native_response"] = native;
    let case = parse_case(&value).expect("cited case parses");
    let manifest = json!({
        "schema_version": 1,
        "waivers": [{
            "id": waiver,
            "surface": surface,
            "behaviour": "The case answers its native contract.",
            "decision": "#25938",
            "replacement": "The asserted native_response."
        }]
    });
    let waivers = WaiverManifest::parse(&manifest.to_string()).expect("synthetic waiver manifest");
    (case, waivers)
}

fn observation(response: Value) -> Observation {
    Observation {
        response,
        db_delta: Vec::new(),
        side_effects: Vec::new(),
    }
}

#[tokio::test]
async fn a_ws_client_leg_rewritten_on_its_way_to_the_backend_is_refused() {
    let (_, case) = v3_case("ws_terminal_list.json");
    let home = tempfile::tempdir().expect("home");
    let mut transports = Transports::recorded();
    transports.ws_hop = Some(WsHop {
        rewrite_client: Some(flip_first_byte),
        ..WsHop::default()
    });
    match observe(&case, home.path(), &open_window(), &transports).await {
        Err(DriverError::Shape(detail)) => assert_eq!(detail, CLIENT_LEG_REFUSAL),
        other => panic!("a rewritten client leg must be refused, got {other:?}"),
    }
}

#[tokio::test]
async fn a_client_leg_that_never_ends_is_a_bounded_shape_error_not_the_refusal() {
    // The hop never forwards the client's end of stream, so the stub's capture of the client
    // leg cannot end. The observation must fail within its bound with an error of its own.
    let (_, case) = v3_case("ws_terminal_list.json");
    let home = tempfile::tempdir().expect("home");
    let mut transports = Transports::recorded();
    transports.ws_hop = Some(WsHop {
        hold_client_leg: true,
        ..WsHop::default()
    });
    let bound = format!("{TIMEOUT:?}");
    match observe(&case, home.path(), &open_window(), &transports).await {
        Err(DriverError::Shape(detail)) => assert!(
            detail != CLIENT_LEG_REFUSAL
                && !detail.contains("client leg")
                && detail.contains(&bound),
            "a capture that never ends must name its {bound} bound and never read as the \
             refusal, got {detail:?}"
        ),
        Err(other) => panic!("a capture that never ends must be a shape error, got {other:?}"),
        Ok(observed) => panic!(
            "a capture that never ends must fail the observation, but it classifies as {:?}",
            classify(&case, &no_waivers(), &observed, &open_window())
        ),
    }
}

#[tokio::test]
async fn a_ws_client_leg_without_a_hop_is_the_invocation() {
    // Control for the rewrite test: the same case through the same stub, unchanged, classifies.
    let (_, case) = v3_case("ws_terminal_list.json");
    let home = tempfile::tempdir().expect("home");
    let observed = observe(&case, home.path(), &open_window(), &Transports::recorded())
        .await
        .expect("observe");
    assert_eq!(
        classify(&case, &no_waivers(), &observed, &open_window()).expect("classify"),
        Replay::Match
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_cli_case_observes_the_stdout_of_its_entry_point() {
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("probe dir");
    let mut transports = Transports::recorded();
    transports.gobby = probe_script(dir.path(), "probe output");
    // A CLI case runs its entry point only against a named daemon; nothing listens at port 1.
    transports.cli_daemon_url = Some("http://127.0.0.1:1".to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let observed = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect("observe");
    assert_eq!(observed.response["stdout"], json!("probe output\n"));
    assert_eq!(
        classify(&case, &no_waivers(), &observed, &open_window()).expect("classify"),
        Replay::Diff {
            pointer: "/response/stdout".to_owned()
        }
    );
}

#[tokio::test]
#[cfg(unix)]
async fn a_missing_cli_entry_point_is_a_typed_error_naming_the_case_and_the_path() {
    // An unsynced checkout has no `.venv`, so the entry point a CLI case runs is absent.
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("checkout dir");
    let absent = dir.path().join(".venv/bin/gobby");
    let mut transports = Transports::recorded();
    transports.gobby = absent.clone();
    transports.cli_daemon_url = Some(PROBE_DAEMON_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let error = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect_err("a missing entry point is refused");

    assert!(
        matches!(
            &error,
            DriverError::MissingCli { case: name, path } if *name == case.name && *path == absent
        ),
        "a missing entry point is not the typed MissingCli error for {} at {}: {error:?}",
        case.name,
        absent.display()
    );
    let message = error.to_string();
    assert!(
        message.contains(&case.name)
            && message.contains(&absent.display().to_string())
            && message.contains("uv sync --frozen"),
        "the error must name the case, the missing path and `uv sync --frozen`: {message}"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn an_entry_point_whose_interpreter_is_gone_is_a_typed_error_naming_the_interpreter() {
    // A venv whose interpreter was removed keeps its entry point, whose `#!` line names it.
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("checkout dir");
    let python = dir.path().join(".venv/bin/python");
    let entry = dir.path().join("gobby");
    std::fs::write(&entry, format!("#!{}\nprint('x')\n", python.display())).expect("write");
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut transports = Transports::recorded();
    transports.gobby = entry;
    transports.cli_daemon_url = Some(PROBE_DAEMON_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let error = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect_err("a missing interpreter is refused");

    assert!(
        matches!(
            &error,
            DriverError::MissingCli { case: name, path } if *name == case.name && *path == python
        ),
        "a missing interpreter is not the typed MissingCli error at {}: {error:?}",
        python.display()
    );
}

#[tokio::test]
#[cfg(unix)]
async fn an_entry_point_whose_bare_name_interpreter_is_gone_names_that_interpreter() {
    // A `#!` line with a relative interpreter name resolves against the working directory, where
    // no file of that name exists, so the spawn fails and the error names the interpreter.
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("checkout dir");
    let interpreter = PathBuf::from("gobby-absent-interpreter-probe");
    assert!(!interpreter.exists(), "the bare name must not exist here");
    let entry = dir.path().join("gobby");
    std::fs::write(&entry, format!("#!{}\nprint('x')\n", interpreter.display())).expect("write");
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut transports = Transports::recorded();
    transports.gobby = entry;
    transports.cli_daemon_url = Some(PROBE_DAEMON_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let error = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect_err("a missing bare-name interpreter is refused");

    assert!(
        matches!(
            &error,
            DriverError::MissingCli { case: name, path } if *name == case.name && *path == interpreter
        ),
        "a missing bare-name interpreter is not the typed MissingCli error naming {}: {error:?}",
        interpreter.display()
    );
    assert!(
        error.to_string().contains("uv sync --frozen"),
        "the error must carry the sync hint: {error}"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn the_debug_form_of_a_missing_entry_point_carries_the_sync_hint() {
    // The replay loops report a failed observation with `{:?}` or `expect`, which print Debug.
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("checkout dir");
    let absent = dir.path().join(".venv/bin/gobby");
    let mut transports = Transports::recorded();
    transports.gobby = absent.clone();
    transports.cli_daemon_url = Some(PROBE_DAEMON_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let error = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect_err("a missing entry point is refused");
    let debug = format!("{error:?}");

    assert!(
        debug.contains("MissingCli")
            && debug.contains(&case.name)
            && debug.contains(&absent.display().to_string())
            && debug.contains("uv sync --frozen"),
        "the Debug form must name the variant, the case, the path and `uv sync --frozen`: {debug}"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn the_replayed_cli_runs_with_test_protection_set() {
    let (_, case) = v3_case("cli_schema_help.json");
    let dir = tempfile::tempdir().expect("probe dir");
    let entry = dir.path().join("gobby-env-probe");
    std::fs::write(
        &entry,
        "#!/bin/sh\nprintf '%s\\n' \"$GOBBY_TEST_PROTECT\"\n",
    )
    .expect("write");
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut transports = Transports::recorded();
    transports.gobby = entry;
    transports.cli_daemon_url = Some(PROBE_DAEMON_URL.to_owned());
    transports.cli_database_url = Some(PROBE_RUN_DATABASE_URL.to_owned());
    let home = tempfile::tempdir().expect("home");
    let observed = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect("observe");

    assert_eq!(observed.response["stdout"], json!("1\n"));
}

/// A stub reply with the recording's two frames and the same normalized fields (`client_id` and
/// `daemon_epoch`), but a different item list, so the only difference is a value.
fn differing_stub_reply() -> Vec<String> {
    vec![
        json!({
            "client_id": "00000000-0000-4000-8000-000000000001",
            "conversation_ids": [],
            "latency": 0.0,
            "type": "connection_established",
            "user_id": "20000000-0000-4000-8000-000000000001"
        })
        .to_string(),
        json!({
            "items": [{"id": "other"}],
            "next_cursor": null,
            "request_id": null,
            "snapshot": {"daemon_epoch": "00000000-0000-4000-8000-000000000002", "seq": 0},
            "type": "terminal_list"
        })
        .to_string(),
    ]
}

#[tokio::test]
async fn a_ws_case_observes_the_reply_its_stub_sends() {
    let (_, case) = v3_case("ws_terminal_list.json");
    let home = tempfile::tempdir().expect("home");
    let stub_reply = differing_stub_reply();
    let mut transports = Transports::recorded();
    transports.ws_reply = Some(stub_reply.clone());
    let observed = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect("observe");
    assert_eq!(observed.response, json!(stub_reply));
    let replay = classify(&case, &no_waivers(), &observed, &open_window()).expect("classify");
    assert_eq!(
        replay,
        Replay::Diff {
            pointer: "/response/1/items".to_owned()
        }
    );
}

#[tokio::test]
async fn a_late_ws_frame_after_the_reply_is_observed_and_is_a_diff() {
    let (_, case) = v3_case("ws_terminal_list.json");
    let home = tempfile::tempdir().expect("home");
    let mut transports = Transports::recorded();
    transports.ws_hop = Some(WsHop {
        late_reply: frame(TEXT_FIN, br#"{"type":"late"}"#, false),
        ..WsHop::default()
    });
    let observed = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect("observe");
    assert_eq!(
        observed.response.as_array().map(Vec::len),
        Some(3),
        "the recording's two frames and the late frame"
    );
    assert_eq!(
        observed.response[2],
        json!(r#"{"type":"late"}"#),
        "the late frame comes last"
    );
    let replay = classify(&case, &no_waivers(), &observed, &open_window()).expect("classify");
    assert!(matches!(replay, Replay::Diff { .. }), "{replay:?}");
}

#[tokio::test]
async fn a_frame_the_peer_sends_before_its_close_is_observed_after_a_quiet_gap() {
    // The hop holds its late write for a long silence after the stub's end of stream, and closes
    // the client leg only after that write, so the frame is still part of the exchange.
    let (_, case) = v3_case("ws_terminal_list.json");
    let home = tempfile::tempdir().expect("home");
    let mut transports = Transports::recorded();
    transports.ws_hop = Some(WsHop {
        late_reply: frame(TEXT_FIN, br#"{"type":"late"}"#, false),
        late_delay: Some(LATE_GAP),
        ..WsHop::default()
    });
    let observed = observe(&case, home.path(), &open_window(), &transports)
        .await
        .expect("observe");
    assert_eq!(
        observed.response.as_array().map(Vec::len),
        Some(3),
        "a frame sent before the peer's close is missed after {LATE_GAP:?} of quiet"
    );
    assert_eq!(
        observed.response[2],
        json!(r#"{"type":"late"}"#),
        "the late frame comes last"
    );
}

#[tokio::test]
async fn a_client_frame_sent_after_the_reply_is_refused() {
    // The client sends one more frame after the stub's reply. The front door forwards it, so the
    // backend's client leg is longer than the invocation and the replay must not match.
    let (_, case) = v3_case("ws_terminal_list.json");
    let home = tempfile::tempdir().expect("home");
    let mut transports = Transports::recorded();
    transports.ws_after_reply = frame(TEXT_FIN, br#"{"type":"terminal_list"}"#, true);
    match observe(&case, home.path(), &open_window(), &transports).await {
        Err(DriverError::Shape(detail)) => assert_eq!(detail, CLIENT_LEG_REFUSAL),
        Err(other) => panic!("a surplus client frame must be a shape error, got {other:?}"),
        Ok(observed) => panic!(
            "a surplus client frame must be refused, but the observation classifies as {:?}",
            classify(&case, &no_waivers(), &observed, &open_window())
        ),
    }
}

#[tokio::test]
async fn a_client_frame_sent_long_after_the_reply_is_refused() {
    // The client holds its surplus frame for a long silence after the stub's reply. The frame is
    // still part of the client leg, so the backend must report it however late it comes.
    let (_, case) = v3_case("ws_terminal_list.json");
    let home = tempfile::tempdir().expect("home");
    let mut transports = Transports::recorded();
    transports.ws_after_reply = frame(TEXT_FIN, br#"{"type":"terminal_list"}"#, true);
    transports.ws_after_reply_delay = LATE_GAP;
    match observe(&case, home.path(), &open_window(), &transports).await {
        Err(DriverError::Shape(detail)) => assert_eq!(detail, CLIENT_LEG_REFUSAL),
        Err(other) => panic!("a late surplus client frame must be a shape error, got {other:?}"),
        Ok(observed) => panic!(
            "a client frame sent {LATE_GAP:?} after the reply must be refused, but the \
             observation classifies as {:?}",
            classify(&case, &no_waivers(), &observed, &open_window())
        ),
    }
}

#[test]
fn a_waiver_surface_of_another_kind_is_a_waiver_error() {
    // A WS case cited by an HTTP-shaped surface, and a CLI case cited by an HTTP-shaped surface.
    // Each carries a native answer of its own kind's shape, which the loader requires.
    for (file, key, native) in [
        (
            "ws_terminal_list.json",
            "WS message terminal_list",
            json!([]),
        ),
        (
            "cli_schema_help.json",
            "CLI gobby schema",
            json!({"exit": 0, "stdout": "", "stderr": ""}),
        ),
    ] {
        let (case, waivers) = cited(
            file,
            "probe.foreign.waived",
            "HTTP GET /api/terminals",
            native.clone(),
            false,
        );
        let observed = observation(native);
        let error =
            classify(&case, &waivers, &observed, &open_window()).expect_err("foreign surface");
        assert!(
            matches!(error, DriverError::Waiver(_)),
            "{file} ({key}): {error:?}"
        );
    }
}

#[test]
fn a_native_extension_citation_classifies_its_native_answer() {
    // The CLI case has no normalizers, so its native answer is compared as written.
    let native = json!({"exit": 0, "stdout": "native", "stderr": ""});
    let (case, waivers) = cited(
        "cli_schema_help.json",
        "probe.cli.native-extension",
        "CLI gobby schema",
        native.clone(),
        true,
    );
    let on_native =
        classify(&case, &waivers, &observation(native), &open_window()).expect("classify native");
    assert_eq!(
        on_native,
        Replay::NativeExtension {
            waiver: "probe.cli.native-extension".to_owned()
        }
    );
    let on_other = classify(
        &case,
        &waivers,
        &observation(json!({"exit": 0, "stdout": "other", "stderr": ""})),
        &open_window(),
    )
    .expect("classify other");
    assert!(matches!(on_other, Replay::Diff { .. }), "{on_other:?}");
}

#[test]
fn a_waived_case_without_its_native_answer_is_a_shape_error() {
    let (case, waivers) = cited(
        "cli_schema_help.json",
        "probe.cli.waived",
        "CLI gobby schema",
        json!({"exit": 0, "stdout": "native", "stderr": ""}),
        false,
    );
    let error = classify(
        &Case {
            native_response: None,
            ..case
        },
        &waivers,
        &observation(json!([])),
        &open_window(),
    )
    .expect_err("no native answer");
    assert!(matches!(error, DriverError::Shape(_)), "{error:?}");
}

#[test]
fn a_ranked_sequence_token_expands_to_its_integer() {
    let window = open_window();
    let mut sequence = 0_u64;
    assert_eq!(expand_token("@seq:7@", &window, &mut sequence), "7");
    assert_eq!(
        sequence, 0,
        "a ranked token leaves the unranked sequence alone"
    );
    let document = expanded(json!({"first": "@seq:2@", "second": "@seq:1@"}), &window);
    assert_eq!(
        document,
        json!({"first": "2", "second": "1"}),
        "each rank expands to its own integer, order kept"
    );
}

#[tokio::test]
async fn a_document_seq_rank_pointer_self_replays() {
    // A recorded dependency add whose answer `id` is ranked instead of written as a literal.
    let (mut value, _) = v3_case("tasks_http_dependency_add_repeat.json");
    value["response"]["body"]["id"] = json!("@seq:1@");
    value["normalizers"] = json!({"/response/body/id": "seq_rank"});
    let ordered: Map<String, Value> = V3_KEY_ORDER
        .iter()
        .filter_map(|key| {
            value
                .get(*key)
                .map(|item| ((*key).to_owned(), item.clone()))
        })
        .collect();
    let case = parse_case(&Value::Object(ordered)).expect("a seq_rank case loads");
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(&case, home.path(), &window, &Transports::recorded())
        .await
        .expect("observe");
    let replay = classify(&case, &no_waivers(), &observed, &window);
    assert!(
        matches!(replay, Ok(Replay::Match)),
        "a ranked sequence token self-replays: {replay:?}"
    );
}

/// The last request body a backend read, if any request reached it.
type Received = Arc<Mutex<Option<Vec<u8>>>>;

/// An HTTP backend that reads each request's whole body, keeps its bytes, and answers the status
/// and JSON body of `answer`.
async fn reading_backend(answer: &Value) -> (SocketAddr, Received) {
    let status = u16::try_from(answer["status"].as_u64().expect("answer status")).expect("u16");
    let body = Bytes::from(serde_json::to_vec(&answer["body"]).expect("answer body"));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let addr = listener.local_addr().expect("backend addr");
    let received = Received::default();
    let kept = received.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (kept, body) = (kept.clone(), body.clone());
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let (kept, body) = (kept.clone(), body.clone());
                    async move {
                        let read = request.into_body().collect().await.map(|b| b.to_bytes());
                        *kept.lock().expect("received") = read.ok().map(|bytes| bytes.to_vec());
                        let response = Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(Full::new(body))
                            .expect("backend response");
                        Ok::<_, Infallible>(response)
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, received)
}

#[tokio::test]
async fn a_large_body_case_sends_the_generated_text_and_observes_its_placeholder() {
    // The backend answers the recording with its placeholder expanded, as the daemon echoes the
    // text it stored, so the observation holds the placeholder only if `observe` contracts it.
    let (_, case) = v3_case("tasks_http_create_large_body.json");
    let window = open_window();
    let request = case.request.clone().expect("a request");
    let sent = serde_json::to_vec(&expand(request["body"].clone()))
        .expect("serialize the expanded body")
        .len();
    let answer = expanded(expand(case.response.clone().expect("a response")), &window);
    let (backend, received) = reading_backend(&answer).await;
    let mut transports = Transports::recorded();
    transports.http_backend = Some(backend);
    let home = tempfile::tempdir().expect("home");

    let observed = observe(&case, home.path(), &window, &transports)
        .await
        .expect("observe");
    let read = received.lock().expect("received").as_ref().map(Vec::len);
    let description = observed.response["body"]["description"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let replay = classify(&case, &no_waivers(), &observed, &window);

    assert_eq!(
        read,
        Some(sent),
        "the backend read {read:?} body bytes; the expanded request body is {sent} bytes"
    );
    assert!(
        description == placeholder(LARGE_BODY_BYTES),
        "the observed description is {} characters, not its placeholder",
        description.len()
    );
    assert!(
        matches!(replay, Ok(Replay::Match)),
        "the large body case replays: {replay:?}"
    );
}

/// The large-body tasks case, in the platform response form when `platform` is set: the loader
/// admits a large-body placeholder in a platform case as it does in any other HTTP case.
fn large_body_case(platform: bool) -> Case {
    let (mut value, _) = v3_case("tasks_http_create_large_body.json");
    if platform {
        value["platform_http"] = Value::Bool(true);
    }
    let ordered: Map<String, Value> = V3_KEY_ORDER
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), value.get(*key)?.clone())))
        .collect();
    let mut case = parse_case(&Value::Object(ordered)).expect("the large-body case loads");
    // The proxy override names the registered family, not the recording group.
    case.family = "tasks".to_owned();
    assert_eq!(
        case.platform_http, platform,
        "the loader did not keep the form"
    );
    case
}

/// One proxy differential leg of `case` against a backend that answers the case's recording with
/// its placeholders expanded, as the daemon echoes the text it stored, and the request body the
/// backend read.
async fn large_body_leg(case: &Case) -> (Result<Observation, DifferentialError>, Option<Vec<u8>>) {
    let answer = expanded(
        expand(case.response.clone().expect("a response")),
        &open_window(),
    );
    let (backend, received) = reading_backend(&answer).await;
    let home = tempfile::tempdir().expect("home");
    let leg = run_leg(
        case,
        FAMILIES,
        RouteBackend::Proxy,
        backend,
        home.path(),
        Extras::default(),
    )
    .await;
    let read = received.lock().expect("received").clone();
    (leg, read)
}

/// The leg of the large-body case sends the expanded request body byte for byte and observes the
/// echoed generated text as its placeholder again.
async fn large_body_leg_description(platform: bool) -> String {
    let case = large_body_case(platform);
    let request = case.request.clone().expect("a request");
    let sent =
        serde_json::to_vec(&expand(request["body"].clone())).expect("serialize the expanded body");

    let (leg, read) = large_body_leg(&case).await;
    let shown = read
        .as_deref()
        .map(|bytes| String::from_utf8_lossy(&bytes[..bytes.len().min(120)]).into_owned());

    assert!(
        read.as_deref() == Some(sent.as_slice()),
        "the leg's backend read {:?} body bytes beginning {shown:?}; the expanded request body is \
         {} bytes",
        read.as_ref().map(Vec::len),
        sent.len()
    );
    let leg = leg.expect("the proxy leg");
    leg.response["body"]["description"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn a_large_body_differential_leg_sends_the_generated_text_and_observes_its_placeholder() {
    let description = large_body_leg_description(false).await;
    assert!(
        description == placeholder(LARGE_BODY_BYTES),
        "the leg's observed description is {} characters, not its placeholder",
        description.len()
    );
}

#[tokio::test]
async fn a_large_body_platform_differential_leg_sends_the_generated_text_and_observes_its_placeholder()
 {
    let description = large_body_leg_description(true).await;
    assert!(
        description == placeholder(LARGE_BODY_BYTES),
        "the leg's observed description is {} characters, not its placeholder",
        description.len()
    );
}
