use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::acp::{CallbackError, SandboxLaunch, SandboxPrepare};
use serde_json::json;

use super::{CallerTurnEnd, ChatMode, Fixture, PROMPT, completed, success_script};

const HOOKS: &str = "GOBBY_HOOKS_DISABLED";
const WEB_CHAT: &str = "GOBBY_WEB_CHAT_CHILD";
const AGENT_TOKEN: &str = "GOBBY_AGENT_API_TOKEN";

async fn assert_launch_refused(fixture: &Fixture) {
    assert_eq!(
        fixture.turn("sandbox", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert!(fixture.record(1).is_none());
    let frames = fixture.frames();
    assert!(frames.iter().any(|frame| frame["type"] == "error"));
    assert_eq!(completed(&frames, "sandbox"), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn enabled_sandbox_launches_only_the_prepared_command_and_cleans_up_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let policy = json!({"enabled": true, "fixture": "isolated"});
    let prepare: SandboxPrepare = Arc::new({
        let calls = calls.clone();
        let cleanups = cleanups.clone();
        let policy = policy.clone();
        move |request| {
            let cleanups = cleanups.clone();
            assert_eq!(calls.fetch_add(1, Ordering::SeqCst), 0);
            assert_eq!(request.options.policy, policy);
            assert_eq!(request.provider, "droid");
            assert_eq!(request.prompt_file, None);
            assert!(
                request
                    .argv
                    .windows(2)
                    .any(|pair| pair[0] == "--auto" && pair[1] == "low")
            );
            assert_eq!(request.env.get(std::ffi::OsStr::new(HOOKS)).unwrap(), "1");
            assert_eq!(
                request.env.get(std::ffi::OsStr::new(WEB_CHAT)).unwrap(),
                "1"
            );
            assert_eq!(
                std::path::Path::new(&request.argv[0]).parent(),
                Some(request.workspace.as_path())
            );
            Box::pin(async move {
                Ok(SandboxLaunch {
                    argv: vec![request.argv[0].clone(), "--fixture-sandbox".into()],
                    environment_overlay: [
                        (HOOKS.into(), "0".into()),
                        (WEB_CHAT.into(), "0".into()),
                        (AGENT_TOKEN.into(), "fixture-token".into()),
                        ("GOBBY_FIXTURE_SANDBOX".into(), "prepared".into()),
                    ]
                    .into(),
                    cleanup: Box::new(move || {
                        cleanups.fetch_add(1, Ordering::SeqCst);
                    }),
                })
            })
        }
    });
    let fixture = Fixture::with_sandbox(
        &success_script(),
        ChatMode::Bypass,
        Some(policy),
        Some(prepare),
    );
    assert_eq!(
        fixture.turn("sandbox", PROMPT).await,
        CallerTurnEnd::Finished
    );
    assert_eq!(completed(&fixture.frames(), "sandbox"), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(cleanups.load(Ordering::SeqCst), 0);
    let child = fixture.record(1).expect("prepared child launched");
    assert_eq!(child.argv.len(), 2);
    assert_eq!(child.argv[1], "--fixture-sandbox");
    for (key, value) in [
        (HOOKS, "1"),
        (WEB_CHAT, "1"),
        ("GOBBY_FIXTURE_SANDBOX", "prepared"),
    ] {
        assert!(
            child
                .env
                .iter()
                .any(|(name, observed)| name == key && observed == value)
        );
    }
    assert!(child.env.iter().all(|(name, _)| name != AGENT_TOKEN));

    fixture.stop().await;
    fixture.stop().await;
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn missing_or_unreadable_sandbox_preparation_refuses_before_spawn() {
    let fixture = Fixture::with_sandbox(
        &success_script(),
        ChatMode::Bypass,
        Some(json!({"enabled": true})),
        None,
    );
    assert_launch_refused(&fixture).await;

    let calls = Arc::new(AtomicUsize::new(0));
    let prepare: SandboxPrepare = Arc::new({
        let calls = calls.clone();
        move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(CallbackError("fixture received unreadable policy".into())) })
        }
    });
    let fixture = Fixture::with_sandbox(
        &success_script(),
        ChatMode::Bypass,
        Some(json!(null)),
        Some(prepare),
    );
    assert_launch_refused(&fixture).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn sandbox_preparation_failure_refuses_before_spawn() {
    let calls = Arc::new(AtomicUsize::new(0));
    let prepare: SandboxPrepare = Arc::new({
        let calls = calls.clone();
        move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(CallbackError("private fixture preparation error".into())) })
        }
    });
    let fixture = Fixture::with_sandbox(
        &success_script(),
        ChatMode::Bypass,
        Some(json!({"enabled": true})),
        Some(prepare),
    );
    assert_launch_refused(&fixture).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sandbox_cleanup_runs_once_when_the_prepared_command_cannot_spawn() {
    let cleanups = Arc::new(AtomicUsize::new(0));
    let prepare: SandboxPrepare = Arc::new({
        let cleanups = cleanups.clone();
        move |request| {
            let cleanups = cleanups.clone();
            Box::pin(async move {
                Ok(SandboxLaunch {
                    argv: vec![
                        request
                            .workspace
                            .join("missing-executable")
                            .into_os_string(),
                    ],
                    environment_overlay: Default::default(),
                    cleanup: Box::new(move || {
                        cleanups.fetch_add(1, Ordering::SeqCst);
                    }),
                })
            })
        }
    });
    let fixture = Fixture::with_sandbox(
        &success_script(),
        ChatMode::Bypass,
        Some(json!({"enabled": true})),
        Some(prepare),
    );
    assert_launch_refused(&fixture).await;
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
}
