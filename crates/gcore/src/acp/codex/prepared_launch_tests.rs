use std::sync::atomic::{AtomicUsize, Ordering};

use crate::acp::SandboxLaunch;

use super::*;

fn prepared(script: &str, cleaned: &Arc<AtomicUsize>) -> CodexLaunchOptions {
    let cleaned = cleaned.clone();
    CodexLaunchOptions {
        command: "/bin/sh".into(),
        global_args: vec!["-c".into(), "exit 99".into()],
        parent_env: [("FIXTURE_OVERLAY".into(), "original".into())]
            .into_iter()
            .collect(),
        prepared_launch: Some(SandboxLaunch {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "prepared-fixture".into(),
                "wrapped-argument".into(),
            ],
            environment_overlay: [("FIXTURE_OVERLAY".into(), "prepared".into())]
                .into_iter()
                .collect(),
            cleanup: Box::new(move || {
                cleaned.fetch_add(1, Ordering::Relaxed);
            }),
        }),
        ..CodexLaunchOptions::default()
    }
}

#[tokio::test]
async fn prepared_argv_and_overlay_reach_child_and_cleanup_runs_once_on_stop() {
    let cleaned = Arc::new(AtomicUsize::new(0));
    let options = prepared(
        r#"test "$#" = 1 && test "$1" = wrapped-argument && test "$FIXTURE_OVERLAY" = prepared || exit 98
trap 'exit 0' TERM
IFS= read -r initialize
echo '{"id":1,"result":{}}'
while IFS= read -r line; do :; done"#,
        &cleaned,
    );
    let client = CodexClient::connect(options, CodexCallbacks::default())
        .await
        .unwrap();
    assert_eq!(cleaned.load(Ordering::Relaxed), 0);
    client.stop().await.unwrap();
    client.stop().await.unwrap();
    drop(client);
    assert_eq!(cleaned.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn failed_prepared_launch_cleans_up_once() {
    for spawn_failure in [false, true] {
        let cleaned = Arc::new(AtomicUsize::new(0));
        let mut options = prepared(
            r#"IFS= read -r initialize
echo '{"id":1,"error":{"code":-32603,"message":"fixture initialize refused"}}'"#,
            &cleaned,
        );
        if spawn_failure {
            options.prepared_launch.as_mut().unwrap().argv[0] =
                "/fixture-codex-wrapper-does-not-exist".into();
        }
        assert!(
            CodexClient::connect(options, CodexCallbacks::default())
                .await
                .is_err()
        );
        assert_eq!(
            cleaned.load(Ordering::Relaxed),
            1,
            "spawn failure {spawn_failure}"
        );
    }
}

#[tokio::test]
async fn prepared_launch_and_attach_are_mutually_exclusive() {
    let cleaned = Arc::new(AtomicUsize::new(0));
    let mut options = prepared("exit 99", &cleaned);
    options.daemon_socket = Some("/fixture-codex-socket-does-not-exist".into());
    let result = CodexClient::connect(options, CodexCallbacks::default()).await;
    assert!(matches!(result, Err(ClientError::Refused(_))));
    assert_eq!(cleaned.load(Ordering::Relaxed), 1);
}
