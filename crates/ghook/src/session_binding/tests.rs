use super::*;

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::net::TcpListener;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use gobby_core::process_identity::current_cli_pid;
use gobby_core::session_credential::{self, SESSION_CREDENTIAL_FIELD, cli_pid_key, provider_key};
use serde_json::{Value, json};
use tempfile::tempdir;

use crate::test_http::read_http_request;
use crate::transport::{DeliveryOutcome, enqueue_to, post_and_cleanup};

const MACHINE_KEY: &str = "machine-key-for-tests";
const TOKEN: &str = "gobby-agent-v1.payload.signature";
const SESSION_UUID: &str = "11111111-1111-4111-8111-111111111111";

fn credential(provider_session_id: &str) -> SessionCredential {
    SessionCredential {
        token: TOKEN.into(),
        session_id: SESSION_UUID.into(),
        project_id: "22222222-2222-4222-8222-222222222222".into(),
        provider_session_id: provider_session_id.into(),
    }
}

fn envelope(provider_session_id: &str, headers: &[(&str, &str)]) -> Envelope {
    let headers: BTreeMap<String, String> = headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    Envelope::new(
        false,
        "PreToolUse".into(),
        json!({"session_id": provider_session_id}),
        "codex".into(),
        headers,
    )
}

/// Run `body` against an isolated home with no managed-run markers.
fn isolated<R>(home: &Path, body: impl FnOnce() -> R) -> R {
    isolated_with(home, &[], body)
}

fn isolated_with<R>(home: &Path, extra: &[(&str, Option<&str>)], body: impl FnOnce() -> R) -> R {
    temp_env::with_vars(
        [
            ("GOBBY_HOME", Some(home.as_os_str())),
            ("GOBBY_AGENT_RUN_ID", None),
            ("GOBBY_MANAGED_EXECUTION_ID", None),
            (gobby_core::grant::MANAGED_BOOTSTRAP_ENV, None),
            (gobby_core::local_token::AGENT_API_TOKEN_ENV, None),
            ("GOBBY_SESSION_ID", None),
        ],
        || {
            let owned: Vec<(&str, Option<&str>)> = extra.to_vec();
            temp_env::with_vars(owned, body)
        },
    )
}

fn machine_key_home() -> tempfile::TempDir {
    let home = tempdir().unwrap();
    fs::write(
        home.path().join("bootstrap.yaml"),
        format!("api_key: {MACHINE_KEY}\n"),
    )
    .unwrap();
    home
}

/// Serve one request, hand its raw text to `check`, and reply 200.
fn serve_once(check: impl FnOnce(&str) + Send + 'static) -> (String, thread::JoinHandle<()>) {
    serve_response("{}".to_owned(), check)
}

fn serve_response(
    body: String,
    check: impl FnOnce(&str) + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request(&mut stream);
        check(&request);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    (format!("http://{addr}"), handle)
}

/// The values of one request header, matched case-insensitively.
fn header_values(request: &str, name: &str) -> Vec<String> {
    let head = request.split("\r\n\r\n").next().unwrap_or_default();
    head.split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim().to_string())
        .collect()
}

/// Store `credential` under the CLI process this test runs in, as ghook stores a mint.
fn store_for_this_cli(home: &Path, credential: &SessionCredential) {
    let cli = current_cli_pid().expect("the parent CLI process is readable");
    session_credential::store(home, &[cli_pid_key(cli)], credential).unwrap();
}

#[test]
fn bound_request_presents_its_session_token_and_no_machine_key() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));

    isolated(home.path(), || {
        let envelope = envelope(
            "sid-1",
            &[
                ("X-Gobby-Session-Id", "sid-1"),
                ("X-Gobby-Project-Id", "project-1"),
            ],
        );
        let inbox = home.path().join("inbox");
        let path = enqueue_to(&envelope, &inbox).unwrap();
        let (url, server) = serve_once(|request| {
            assert_eq!(
                header_values(request, "Authorization"),
                vec![format!("Bearer {TOKEN}")]
            );
            assert_eq!(
                header_values(request, "X-Gobby-Session-Id"),
                vec![SESSION_UUID]
            );
            assert_eq!(
                header_values(request, "X-Gobby-Project-Id"),
                vec!["project-1"]
            );
            assert!(
                !request.contains(MACHINE_KEY),
                "machine key must not be sent"
            );
        });

        let report = post_and_cleanup(&envelope, &path, &url);
        server.join().unwrap();
        assert_eq!(report.outcome, DeliveryOutcome::Delivered);
    });
}

#[test]
fn unbound_request_sends_machine_key_and_no_session_selector() {
    let home = machine_key_home();

    isolated(home.path(), || {
        let envelope = envelope(
            "sid-1",
            &[
                ("X-Gobby-Session-Id", "sid-1"),
                ("X-Gobby-Terminal-Context", r#"{"parent_pid": 4242}"#),
                ("X-Gobby-Project-Id", "project-1"),
            ],
        );
        let inbox = home.path().join("inbox");
        let path = enqueue_to(&envelope, &inbox).unwrap();
        let (url, server) = serve_once(|request| {
            assert_eq!(
                header_values(request, "Authorization"),
                vec![format!("Bearer {MACHINE_KEY}")]
            );
            assert!(header_values(request, "X-Gobby-Session-Id").is_empty());
            assert!(header_values(request, "X-Gobby-Terminal-Context").is_empty());
            assert_eq!(
                header_values(request, "X-Gobby-Project-Id"),
                vec!["project-1"]
            );
        });

        let report = post_and_cleanup(&envelope, &path, &url);
        server.join().unwrap();
        assert_eq!(report.outcome, DeliveryOutcome::Delivered);
    });
}

#[test]
fn this_clis_credential_for_another_provider_session_is_not_used() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-other"));

    isolated(home.path(), || {
        assert!(matches!(
            caller_for(&envelope("sid-1", &[])),
            Caller::Unbound
        ));
    });
}

#[test]
fn the_session_an_envelope_names_never_selects_a_credential() {
    // Any process can put another session's id in its hook body, so a record kept under
    // that provider session is never loaded: only this CLI's own record speaks for it.
    let home = machine_key_home();
    session_credential::store(home.path(), &[provider_key("sid-1")], &credential("sid-1")).unwrap();

    isolated(home.path(), || {
        assert!(matches!(
            caller_for(&envelope("sid-1", &[])),
            Caller::Unbound
        ));
    });
}

#[test]
fn a_managed_run_keeps_its_ordinary_identity() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));

    isolated_with(
        home.path(),
        &[("GOBBY_AGENT_RUN_ID", Some("run-1"))],
        || {
            let caller = caller_for(&envelope("sid-1", &[]));
            assert!(matches!(caller, Caller::Managed));
            assert!(!caller.is_unspawned());
        },
    );
}

fn shared_host() -> Option<ProcessInfo> {
    Some(ProcessInfo {
        parent: None,
        name: "codex".into(),
        argv: Some(
            ["codex", "app-server", "--managed-daemon"]
                .map(str::to_owned)
                .into(),
        ),
    })
}

fn unreadable_codex_parent() -> Option<ProcessInfo> {
    Some(ProcessInfo {
        parent: None,
        name: "codex".into(),
        argv: None,
    })
}

fn credential_response() -> String {
    json!({
        "continue": true,
        SESSION_CREDENTIAL_FIELD: {
            "token": TOKEN,
            "session_id": SESSION_UUID,
            "project_id": "22222222-2222-4222-8222-222222222222"
        }
    })
    .to_string()
}

#[test]
fn a_shared_hosts_hook_presents_no_stored_credential() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));
    isolated(home.path(), || {
        let caller = caller_for_with_parent(&envelope("sid-1", &[]), shared_host);
        assert!(
            matches!(caller, Caller::Unbound),
            "shared-host caller must use machine identity"
        );
        assert_eq!(
            record_count(home.path()),
            1,
            "the old record is left in place"
        );
    });
}

#[test]
fn a_shared_hosts_response_credential_is_not_kept() {
    let home = machine_key_home();
    isolated(home.path(), || {
        let body = credential_response();
        let stripped =
            remember_response_credential_with_parent(&envelope("sid-1", &[]), &body, shared_host);
        assert!(
            serde_json::from_str::<Value>(&stripped)
                .is_ok_and(|rest| rest == json!({"continue": true})),
            "response must contain only the hook decision"
        );
        assert_eq!(
            record_count(home.path()),
            0,
            "shared-host response must leave no record"
        );
    });
}

#[test]
fn an_unreadable_codex_parent_keeps_no_credential() {
    let (records, caller) = observe_parent_cache(unreadable_codex_parent);
    assert_eq!(records, 0);
    assert!(matches!(caller, Caller::Unbound));
}

#[test]
fn an_unreadable_parent_process_keeps_no_credential() {
    let (records, caller) = observe_parent_cache(|| None);
    assert_eq!(records, 0);
    assert!(matches!(caller, Caller::Unbound));
}

#[test]
fn a_codex_parent_with_empty_arguments_keeps_no_credential() {
    let (records, caller) = observe_parent_cache(|| {
        Some(ProcessInfo {
            parent: None,
            name: "codex".into(),
            argv: Some(Vec::new()),
        })
    });
    assert_eq!(records, 0);
    assert!(matches!(caller, Caller::Unbound));
}

fn observe_parent_cache(parent: impl Fn() -> Option<ProcessInfo>) -> (usize, Caller) {
    let home = machine_key_home();
    isolated(home.path(), || {
        let request = envelope("sid-1", &[]);
        let body = credential_response();
        let stripped = remember_response_credential_with_parent(&request, &body, &parent);
        assert!(
            serde_json::from_str::<Value>(&stripped)
                .is_ok_and(|rest| rest == json!({"continue": true})),
            "response must contain only the hook decision"
        );
        let records = record_count(home.path());
        store_for_this_cli(home.path(), &credential("sid-1"));
        (records, caller_for_with_parent(&request, parent))
    })
}

#[test]
fn an_ordinary_codex_parent_stores_and_presents_its_credential() {
    let home = machine_key_home();
    isolated(home.path(), || {
        let parent = || {
            Some(ProcessInfo {
                parent: None,
                name: "codex".into(),
                argv: Some(vec!["codex".into(), "--no-daemon".into()]),
            })
        };
        let request = envelope("sid-1", &[]);
        let body = credential_response();
        let stripped = remember_response_credential_with_parent(&request, &body, parent);
        assert!(
            serde_json::from_str::<Value>(&stripped)
                .is_ok_and(|rest| rest == json!({"continue": true}))
        );
        assert_eq!(record_count(home.path()), 1);
        assert!(matches!(
            caller_for_with_parent(&request, parent),
            Caller::Bound(record) if record.token == TOKEN && record.provider_session_id == "sid-1"
        ));
    });
}

#[test]
fn a_managed_run_under_a_shared_host_is_unchanged() {
    let home = machine_key_home();
    isolated_with(
        home.path(),
        &[("GOBBY_AGENT_RUN_ID", Some("run-1"))],
        || {
            let request = envelope("sid-1", &[]);
            let caller = caller_for_with_parent(&request, shared_host);
            assert!(matches!(caller, Caller::Managed));

            let body = credential_response();
            let stripped = remember_response_credential_with_parent(&request, &body, shared_host);
            assert!(
                serde_json::from_str::<Value>(&stripped)
                    .is_ok_and(|rest| rest == json!({"continue": true}))
            );
            assert_eq!(record_count(home.path()), 1);
        },
    );
}

fn session_start_envelope(provider_session_id: &str, source: &str) -> Envelope {
    Envelope::new(
        true,
        "session-start".into(),
        json!({"session_id": provider_session_id, "source": source}),
        "claude".into(),
        BTreeMap::new(),
    )
}

fn record_count(home: &Path) -> usize {
    fs::read_dir(home.join("session-credentials"))
        .map(|entries| entries.count())
        .unwrap_or(0)
}

#[test]
fn response_credential_is_stored_for_this_cli_only_and_stripped() {
    let home = machine_key_home();
    let body = json!({
        "continue": true,
        SESSION_CREDENTIAL_FIELD: {
            "token": TOKEN,
            "session_id": SESSION_UUID,
            "project_id": "22222222-2222-4222-8222-222222222222"
        }
    })
    .to_string();

    isolated(home.path(), || {
        let stripped = remember_response_credential(&envelope("sid-1", &[]), &body).into_owned();

        let rest: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(rest, json!({"continue": true}));
        assert!(session_credential::bound_for_provider(home.path(), "sid-1").is_none());
        let cli = current_cli_pid().expect("the parent CLI process is readable");
        let by_cli = session_credential::load(home.path(), &cli_pid_key(cli))
            .expect("record stored under the CLI key");
        assert_eq!(by_cli.token, TOKEN);
        assert_eq!(by_cli.provider_session_id, "sid-1");
        assert_eq!(
            record_count(home.path()),
            1,
            "the CLI key only; the provider session is not a key"
        );
    });
}

fn agy_envelope(hook_type: &str, conversation_id: &str) -> Envelope {
    Envelope::new(
        false,
        hook_type.into(),
        json!({"conversationId": conversation_id}),
        "agy".into(),
        BTreeMap::new(),
    )
}

#[test]
fn antigravity_conversation_id_binds_the_minted_credential() {
    let home = machine_key_home();
    let body = json!({
        "continue": true,
        SESSION_CREDENTIAL_FIELD: {
            "token": TOKEN,
            "session_id": SESSION_UUID,
            "project_id": "22222222-2222-4222-8222-222222222222"
        }
    })
    .to_string();

    isolated(home.path(), || {
        remember_response_credential(&agy_envelope("PreInvocation", "conv-1"), &body);

        let cli = current_cli_pid().expect("the parent CLI process is readable");
        let stored = session_credential::load(home.path(), &cli_pid_key(cli))
            .expect("Antigravity's minted credential is stored under its CLI");
        assert_eq!(stored.provider_session_id, "conv-1");
        match caller_for(&agy_envelope("PreToolUse", "conv-1")) {
            Caller::Bound(credential) => assert_eq!(credential.token, TOKEN),
            other => panic!("expected the stored credential, got {other:?}"),
        }
    });
}

#[test]
fn a_session_start_replaces_the_old_record_after_key_activation() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));

    isolated(home.path(), || {
        let envelope = session_start_envelope("sid-1", "resume");
        let path = enqueue_to(&envelope, &home.path().join("inbox")).unwrap();
        let body = json!({SESSION_CREDENTIAL_FIELD: {
            "token": "fresh-daemon-token",
            "session_id": SESSION_UUID,
            "project_id": "22222222-2222-4222-8222-222222222222"
        }})
        .to_string();
        let (url, server) = serve_response(body, |request| {
            assert_eq!(
                header_values(request, "Authorization"),
                vec![format!("Bearer {MACHINE_KEY}")]
            );
        });

        let report = post_and_cleanup(&envelope, &path, &url);
        server.join().unwrap();

        assert_eq!(report.outcome, DeliveryOutcome::Delivered);
        let cli = current_cli_pid().expect("the parent CLI process is readable");
        let restored = session_credential::load(home.path(), &cli_pid_key(cli))
            .expect("the fresh credential replaces the CLI's record");
        assert_eq!(restored.token, "fresh-daemon-token");
        assert_eq!(restored.session_id, SESSION_UUID);
        assert!(session_credential::bound_for_provider(home.path(), "sid-1").is_none());
    });
}

#[test]
fn every_unspawned_session_start_can_remint_after_key_activation() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));

    isolated(home.path(), || {
        for hook_type in ["session-start", "SessionStart"] {
            for source in ["startup", "resume", "clear"] {
                let mut start = session_start_envelope("sid-1", source);
                start.hook_type = hook_type.into();
                assert!(
                    matches!(caller_for(&start), Caller::Unbound),
                    "{hook_type} with source {source} must reattest and mint a fresh credential"
                );
            }
        }
    });
}

#[test]
fn delivered_report_never_holds_the_session_credential() {
    let home = machine_key_home();
    let response_body = json!({
        "continue": true,
        SESSION_CREDENTIAL_FIELD: {
            "token": TOKEN,
            "session_id": SESSION_UUID,
            "project_id": "22222222-2222-4222-8222-222222222222"
        }
    })
    .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{response_body}",
            response_body.len()
        );
        stream.write_all(reply.as_bytes()).unwrap();
    });

    isolated(home.path(), || {
        let envelope = envelope("sid-1", &[]);
        let path = enqueue_to(&envelope, &home.path().join("inbox")).unwrap();
        let report = post_and_cleanup(&envelope, &path, &url);
        server.join().unwrap();

        assert_eq!(report.outcome, DeliveryOutcome::Delivered);
        let body = report.response_body.expect("delivered body");
        assert!(
            !body.contains(TOKEN),
            "the report must never hold the token"
        );
        assert!(!body.contains(SESSION_CREDENTIAL_FIELD));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"continue": true})
        );
        let cli = current_cli_pid().expect("the parent CLI process is readable");
        assert!(
            session_credential::load(home.path(), &cli_pid_key(cli)).is_some(),
            "the credential is still recorded for this CLI"
        );
    });
}

const REFUSED: &str = r#"{"code":"capability_expired"}"#;

/// Answer one connection per reply, in order, and return the raw requests received.
/// A reply nobody asks for fails the test instead of hanging it.
fn serve_replies(replies: Vec<(u16, String)>) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for (index, (status, body)) in replies.into_iter().enumerate() {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "reply {index} was never asked for"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("accept failed: {err}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            requests.push(read_http_request(&mut stream));
            write!(
                stream,
                "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn a_bound_post_refused_401_is_resent_once_with_the_machine_key() {
    const FRESH_TOKEN: &str = "gobby-agent-v1.fresh.signature";
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));
    let reissued = json!({
        "continue": true,
        SESSION_CREDENTIAL_FIELD: {
            "token": FRESH_TOKEN,
            "session_id": SESSION_UUID,
            "project_id": "22222222-2222-4222-8222-222222222222"
        }
    })
    .to_string();

    isolated(home.path(), || {
        let envelope = envelope("sid-1", &[("X-Gobby-Session-Id", "sid-1")]);
        let path = enqueue_to(&envelope, &home.path().join("inbox")).unwrap();
        let (url, server) = serve_replies(vec![(401, REFUSED.to_owned()), (200, reissued)]);

        let report = post_and_cleanup(&envelope, &path, &url);
        let requests = server.join().unwrap();

        assert_eq!(report.outcome, DeliveryOutcome::Delivered);
        assert_eq!(report.status_code, Some(200));
        let (refused, resent) = (&requests[0], &requests[1]);
        assert_eq!(
            header_values(refused, "Authorization"),
            vec![format!("Bearer {TOKEN}")]
        );
        assert_eq!(
            header_values(resent, "Authorization"),
            vec![format!("Bearer {MACHINE_KEY}")]
        );
        assert!(
            header_values(resent, "X-Gobby-Session-Id").is_empty(),
            "the machine key never travels with a session selector"
        );
        let envelope_id = header_values(refused, "X-Gobby-Envelope-Id");
        assert_eq!(envelope_id.len(), 1);
        assert_eq!(header_values(resent, "X-Gobby-Envelope-Id"), envelope_id);
        assert_eq!(
            refused.split("\r\n\r\n").nth(1),
            resent.split("\r\n\r\n").nth(1),
            "the resend carries the same envelope"
        );

        let body = report.response_body.expect("delivered body");
        assert!(!body.contains(FRESH_TOKEN));
        let cli = current_cli_pid().expect("the parent CLI process is readable");
        let stored = session_credential::load(home.path(), &cli_pid_key(cli))
            .expect("the re-issued credential is recorded for this CLI");
        assert_eq!(stored.token, FRESH_TOKEN);
    });
}

#[test]
fn a_resent_post_refused_again_is_not_sent_a_third_time() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));

    isolated(home.path(), || {
        let envelope = envelope("sid-1", &[]);
        let path = enqueue_to(&envelope, &home.path().join("inbox")).unwrap();
        let (url, server) =
            serve_replies(vec![(401, REFUSED.to_owned()), (401, REFUSED.to_owned())]);

        let report = post_and_cleanup(&envelope, &path, &url);
        let requests = server.join().unwrap();

        // The listener is gone once both replies are sent, so a third post would
        // report a transport error instead of this status.
        assert_eq!(requests.len(), 2);
        assert_eq!(report.outcome, DeliveryOutcome::Enqueued);
        assert_eq!(report.status_code, Some(401));
        assert_eq!(report.response_body.as_deref(), Some(REFUSED));
    });
}

#[test]
fn an_unbound_post_refused_401_is_not_resent() {
    let home = machine_key_home();

    isolated(home.path(), || {
        let envelope = envelope("sid-1", &[]);
        let path = enqueue_to(&envelope, &home.path().join("inbox")).unwrap();
        let (url, server) = serve_replies(vec![(401, REFUSED.to_owned())]);

        let report = post_and_cleanup(&envelope, &path, &url);
        let requests = server.join().unwrap();

        assert_eq!(requests.len(), 1);
        assert_eq!(
            header_values(&requests[0], "Authorization"),
            vec![format!("Bearer {MACHINE_KEY}")]
        );
        assert_eq!(report.outcome, DeliveryOutcome::Enqueued);
        assert_eq!(report.status_code, Some(401));
    });
}

#[test]
fn a_bound_post_refused_for_another_reason_is_not_resent() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));

    isolated(home.path(), || {
        let envelope = envelope("sid-1", &[("X-Gobby-Session-Id", "sid-1")]);
        let path = enqueue_to(&envelope, &home.path().join("inbox")).unwrap();
        let forbidden = r#"{"code":"session_claimant_mismatch"}"#.to_owned();
        let (url, server) = serve_replies(vec![(403, forbidden)]);

        let report = post_and_cleanup(&envelope, &path, &url);
        let requests = server.join().unwrap();

        assert_eq!(requests.len(), 1);
        assert_eq!(
            header_values(&requests[0], "Authorization"),
            vec![format!("Bearer {TOKEN}")]
        );
        assert_eq!(report.status_code, Some(403));
    });
}

#[test]
fn a_managed_runs_post_refused_401_is_not_resent() {
    let home = machine_key_home();
    store_for_this_cli(home.path(), &credential("sid-1"));

    isolated_with(
        home.path(),
        &[("GOBBY_AGENT_RUN_ID", Some("run-1"))],
        || {
            let envelope = envelope("sid-1", &[]);
            let path = enqueue_to(&envelope, &home.path().join("inbox")).unwrap();
            let (url, server) = serve_replies(vec![(401, REFUSED.to_owned())]);

            let report = post_and_cleanup(&envelope, &path, &url);
            let requests = server.join().unwrap();

            assert_eq!(requests.len(), 1);
            assert_eq!(report.status_code, Some(401));
        },
    );
}
