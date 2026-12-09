use super::super::operations::{grant_error_from_ai, presented_grant};
use super::*;
use crate::ai_types::AiError;
use crate::config::AiCapability;
use crate::grant::{
    CALLER_PROJECT_HEADER, GRANT_HEADER, GrantError, MACHINE_HEADER, TARGET_PROJECT_HEADER,
};
use crate::local_token::AUTHORIZATION_HEADER;
use crate::test_http::read_http_request;
use std::io::Write;
use std::net::TcpListener;
use std::sync::mpsc;

fn context_without_grant() -> AiContext {
    let mut cfg = test_context(None);
    cfg.grant = None;
    cfg
}

fn deny_bundle_capability(cfg: &mut AiContext, capability: AiCapability) {
    let Some(state) = cfg.grant.as_mut() else {
        panic!("test context must carry a grant snapshot");
    };
    match capability {
        AiCapability::Embed => {
            state.bundle.capabilities.embed = crate::grant::AiCapability::Unavailable {};
        }
        AiCapability::AudioTranscribe | AiCapability::AudioTranslate => {
            state.bundle.capabilities.audio_transcribe = crate::grant::AiCapability::Unavailable {};
        }
        AiCapability::TextGenerate | AiCapability::ToolChat => {
            state.bundle.capabilities.text_generate = crate::grant::AiCapability::Unavailable {};
        }
    }
}

fn isolated_home() -> (tempfile::TempDir, EnvGuard) {
    let home = temp_home();
    let env = EnvGuard::set_home(home.path());
    write_daemon_files(home.path(), 9, "unused-token");
    // SAFETY: EnvGuard holds TEST_ENV_LOCK and restores GOBBY_DAEMON_URL on drop.
    // An unroutable URL beats cwd-based resolution of a locally running daemon.
    unsafe {
        std::env::set_var("GOBBY_DAEMON_URL", "http://127.0.0.1:1");
    }
    (home, env)
}

#[test]
fn presented_grant_reuses_caller_root_and_preserves_grant_errors() {
    let (home, _env) = isolated_home();
    let cfg = context_without_grant();

    let missing_root = presented_grant(&cfg, None).expect_err("no root cannot acquire");
    assert!(
        matches!(missing_root, AiError::NotConfigured { .. }),
        "{missing_root:?}"
    );

    let error = presented_grant(&cfg, Some(home.path())).expect_err("temp root is not a project");
    match error {
        AiError::Grant { source } => {
            assert!(
                matches!(source, GrantError::Malformed(_)),
                "typed grant error, got {source:?}"
            );
        }
        other => panic!("acquire failure must stay typed Grant, got {other:?}"),
    }
}

#[test]
fn presented_grant_reacquires_a_snapshot_past_half_its_lifetime() {
    let (home, _env) = isolated_home();
    let now = crate::grant::unix_now();
    let mut cfg = test_context(None);
    let state = cfg.grant.as_mut().expect("test context carries a grant");
    state.bundle.issued_at = now - 100;
    state.bundle.expires_at = now + 3_000;
    let fresh = state.bundle.clone();
    assert_eq!(
        presented_grant(&cfg, Some(home.path())).expect("fresh snapshot is reused"),
        fresh
    );

    let state = cfg.grant.as_mut().expect("test context carries a grant");
    state.bundle.expires_at = now + 10;
    let aging = state.bundle.clone();
    // The temp root is not a project, so the fallback acquire fails typed:
    // proof the aging snapshot was not presented again.
    let error = presented_grant(&cfg, Some(home.path())).expect_err("aging snapshot reacquires");
    assert!(
        matches!(
            error,
            AiError::Grant {
                source: GrantError::Malformed(_)
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        presented_grant(&cfg, None).expect("no root keeps the snapshot"),
        aging
    );
}

#[test]
fn grant_error_from_ai_preserves_taxonomy() {
    assert_eq!(
        grant_error_from_ai(&AiError::from(GrantError::Expired)),
        Some(GrantError::Expired)
    );
    assert_eq!(
        grant_error_from_ai(&AiError::from(GrantError::DaemonRequired)),
        Some(GrantError::DaemonRequired)
    );
    assert_eq!(
        grant_error_from_ai(&AiError::HttpStatus {
            status: 409,
            body: Some("stale_epoch".to_string()),
        }),
        Some(GrantError::Malformed("stale_epoch".to_string()))
    );
    assert_eq!(
        grant_error_from_ai(&AiError::not_configured(None, "grant expired")),
        None
    );
}

#[test]
fn embed_gates_acquired_bundle_when_context_grant_is_none() {
    let (_home, _env) = isolated_home();
    let cfg = context_without_grant();
    let error = embed_via_daemon(&cfg, &["query".to_string()], false)
        .expect_err("missing grant must not send");
    assert!(
        matches!(error, AiError::Grant { .. } | AiError::NotConfigured { .. }),
        "{error:?}"
    );
}

#[test]
fn embed_gates_acquired_bundle_capability() {
    let (_home, _env) = isolated_home();
    let mut cfg = test_context(None);
    deny_bundle_capability(&mut cfg, AiCapability::Embed);
    let error = embed_via_daemon(&cfg, &["query".to_string()], false)
        .expect_err("bundle without embed must fail");
    match error {
        AiError::CapabilityUnavailable { capability, .. } => {
            assert_eq!(capability, "embed");
        }
        other => panic!("expected CapabilityUnavailable, got {other:?}"),
    }
}

#[test]
fn transcribe_gates_acquired_bundle_capability() {
    let (_home, _env) = isolated_home();
    let mut cfg = test_context(None);
    deny_bundle_capability(&mut cfg, AiCapability::AudioTranscribe);
    let error = transcribe_via_daemon(
        &cfg,
        b"audio".to_vec(),
        "clip.m4a",
        "audio/mp4",
        DaemonTranscriptionOptions::default(),
    )
    .expect_err("bundle without audio must fail");
    match error {
        AiError::CapabilityUnavailable { capability, .. } => {
            assert_eq!(capability, "audio_transcribe");
        }
        other => panic!("expected CapabilityUnavailable, got {other:?}"),
    }
}

#[test]
fn generate_gates_acquired_bundle_capability() {
    let (_home, _env) = isolated_home();
    let mut cfg = test_context(None);
    deny_bundle_capability(&mut cfg, AiCapability::TextGenerate);
    let error =
        generate_via_daemon(&cfg, "prompt", None).expect_err("bundle without text must fail");
    match error {
        AiError::CapabilityUnavailable { capability, .. } => {
            assert_eq!(capability, "text_generate");
        }
        other => panic!("expected CapabilityUnavailable, got {other:?}"),
    }
}

/// Answers one request. Sends the listener's name and how many credential and identity
/// headers it was sent before answering, and never the header values.
fn answer_once(
    name: &'static str,
    status: &'static str,
    headers: String,
    sender: mpsc::Sender<(&'static str, usize)>,
) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a listener");
    let address = listener.local_addr().expect("local addr");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept a request");
        let request = read_http_request(&mut stream).expect("read the request");
        let sent = request
            .lines()
            .take_while(|line| !line.is_empty())
            .filter(|line| {
                line.split_once(':').is_some_and(|(header, _)| {
                    [
                        AUTHORIZATION_HEADER,
                        GRANT_HEADER,
                        MACHINE_HEADER,
                        CALLER_PROJECT_HEADER,
                        TARGET_PROJECT_HEADER,
                    ]
                    .iter()
                    .any(|expected| header.eq_ignore_ascii_case(expected))
                })
            })
            .count();
        sender.send((name, sent)).expect("record the request");
        write!(
            stream,
            "HTTP/1.1 {status}\r\n{headers}content-length: 0\r\nconnection: close\r\n\r\n"
        )
        .expect("answer the request");
    });
    address
}

/// reqwest keeps custom headers on a redirect to another origin.
#[test]
fn daemon_request_does_not_follow_redirects() {
    let (sender, requests) = mpsc::channel();
    let target = answer_once("target", "200 OK", String::new(), sender.clone());
    let daemon = answer_once(
        "daemon",
        "307 Temporary Redirect",
        format!("location: http://{target}/\r\n"),
        sender,
    );
    let home = temp_home();
    let _env = EnvGuard::set_home(home.path());
    write_daemon_files(home.path(), daemon.port(), "synthetic-token");

    let result = embed_via_daemon(
        &test_context(Some("project-123")),
        &["query".to_string()],
        false,
    );

    let status = match &result {
        Err(AiError::HttpStatus { status, .. }) => Some(*status),
        _ => None,
    };
    assert_eq!(
        (status, requests.try_iter().collect::<Vec<_>>()),
        (Some(307), vec![("daemon", 5)]),
        "(status returned, credential and identity headers each listener was sent)"
    );
}
