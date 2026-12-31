use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use axum::http::{StatusCode, header::RETRY_AFTER};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use gobby_comms::send::{CommsSend, SendOutcome, SendRequest};
use gobby_comms::telegram_adapter::TelegramAdapter;
use gobby_daemon::comms_activation::OperatorIoInputs;
use gobby_daemon::comms_activation::providers::LoopbackEndpoints;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::fixtures::{Rig, RigOptions, WAIT, channel};

async fn send(
    sender: &dyn CommsSend,
    channel_name: &str,
    destination: &str,
) -> Result<SendOutcome> {
    let request = SendRequest::Message {
        channel_name: channel_name.to_owned(),
        content: "synthetic rate limit check".to_owned(),
        session_id: None,
        callback_project_id: None,
        metadata: Some(
            [("platform_destination".to_owned(), json!(destination))]
                .into_iter()
                .collect(),
        ),
    };
    timeout(WAIT, sender.send(&request))
        .await?
        .map_err(|error| anyhow::anyhow!("native sender rejected the fixture request: {error:?}"))
}

pub(super) fn replies(calls: &AtomicUsize, success: Value, telegram: bool) -> Response {
    let retry = match calls.fetch_add(1, Ordering::Relaxed) {
        0..=2 => 0,
        3 => 120,
        _ => return Json(success).into_response(),
    };
    if telegram {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "parameters": {"retry_after": retry}})),
        )
            .into_response();
    }
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(RETRY_AFTER, retry.to_string())],
    )
        .into_response()
}

async fn assert_feedback(
    rig: &Rig,
    calls: &AtomicUsize,
    channel_type: &str,
    config: Value,
    destination: &str,
) -> Result<()> {
    let runtime = rig.activation.runtime();
    let limited = channel("limited", channel_type, config.clone());
    let unaffected = channel("unaffected", channel_type, config);
    for row in [&limited, &unaffected] {
        rig.seed_channel(row).await?;
        runtime
            .activate(row)
            .await
            .expect("fixture channel activates");
    }

    assert_hold(rig, calls, &limited.name, &unaffected.name, destination).await
}

pub(super) async fn assert_hold(
    rig: &Rig,
    calls: &AtomicUsize,
    limited: &str,
    unaffected: &str,
    destination: &str,
) -> Result<()> {
    let sender = rig.activation.sender();
    let initial = send(sender, limited, destination).await?;
    assert!(matches!(initial, SendOutcome::Failed { .. }));
    assert_eq!(calls.load(Ordering::Relaxed), 4, "four genuine 429 replies");

    let unaffected = send(sender, unaffected, destination).await?;
    assert!(matches!(unaffected, SendOutcome::Sent(_)));
    assert_held(sender, limited, destination).await?;
    assert_eq!(calls.load(Ordering::Relaxed), 5, "no HTTP call during hold");
    Ok(())
}

async fn assert_held(sender: &dyn CommsSend, name: &str, destination: &str) -> Result<()> {
    let held = send(sender, name, destination).await?;
    assert!(
        matches!(held, SendOutcome::Failed { error: Some(error), .. } if error == "rate limit wait exceeded"),
        "the next send must honor the channel's 429 hold"
    );
    Ok(())
}

#[derive(Default)]
struct HeldReply {
    entered: Notify,
    release: Notify,
}

async fn slack_fixture(hold: Option<Arc<HeldReply>>) -> Result<(Rig, Arc<AtomicUsize>)> {
    let calls = Arc::new(AtomicUsize::new(0));
    let peer_calls = Arc::clone(&calls);
    let api = Rig::serve(
        Router::new()
            .route(
                "/auth.test",
                post(|| async { Json(json!({"ok": true, "user_id": "UBOT0000"})) }),
            )
            .route(
                "/chat.postMessage",
                post(move || {
                    let calls = Arc::clone(&peer_calls);
                    let hold = hold.clone();
                    async move {
                        if let Some(hold) = hold.filter(|_| calls.load(Ordering::Relaxed) == 3) {
                            hold.entered.notify_one();
                            hold.release.notified().await;
                        }
                        replies(
                            &calls,
                            json!({"ok": true, "ts": "1800000000.000900"}),
                            false,
                        )
                    }
                }),
            ),
    )
    .await?;
    let rig = Rig::compose(RigOptions {
        endpoints: LoopbackEndpoints {
            slack_api: Some(format!("http://{api}/")),
            ..LoopbackEndpoints::default()
        },
        base_url: None,
        operator: None,
    })?;
    rig.seed_secret("RATE_LIMIT_SLACK_BOT", "synthetic bot")
        .await?;
    rig.seed_secret("RATE_LIMIT_SLACK_SIGNING", "synthetic signing")
        .await?;
    Ok((rig, calls))
}

fn slack_config() -> Value {
    json!({
        "bot_token": "$secret:RATE_LIMIT_SLACK_BOT",
        "signing_secret": "$secret:RATE_LIMIT_SLACK_SIGNING",
    })
}

#[tokio::test]
async fn slack_429_reaches_only_its_channel_limiter() -> Result<()> {
    let (rig, calls) = slack_fixture(None).await?;
    assert_feedback(&rig, &calls, "slack", slack_config(), "C0000SYNTH").await
}

#[tokio::test]
async fn a_channel_hold_survives_deactivation_and_reactivation() -> Result<()> {
    let (rig, calls) = slack_fixture(None).await?;
    let row = channel("reactivated", "slack", slack_config());
    let runtime = rig.activation.runtime();
    let sender = rig.activation.sender();
    let destination = "C0000SYNTH";
    rig.seed_channel(&row).await?;
    runtime
        .activate(&row)
        .await
        .expect("initial channel activates");
    let initial = send(sender, &row.name, destination).await?;
    assert!(matches!(initial, SendOutcome::Failed { .. }));
    assert_eq!(calls.load(Ordering::Relaxed), 4);
    assert_held(sender, &row.name, destination).await?;

    runtime.deactivate(&row.name, Some(&row)).await;
    runtime
        .activate(&row)
        .await
        .expect("same channel reactivates");
    assert_held(sender, &row.name, destination).await?;
    assert_eq!(calls.load(Ordering::Relaxed), 4);
    Ok(())
}

#[tokio::test]
async fn a_429_from_a_replaced_adapter_leaves_the_replacement_ready() -> Result<()> {
    let held = Arc::new(HeldReply::default());
    let (rig, calls) = slack_fixture(Some(Arc::clone(&held))).await?;
    let row = channel("replaced", "slack", slack_config());
    let runtime = rig.activation.runtime();
    let sender = rig.activation.sender();
    let destination = "C0000SYNTH";
    rig.seed_channel(&row).await?;
    runtime
        .activate(&row)
        .await
        .expect("initial channel activates");

    let previous = send(sender, &row.name, destination);
    tokio::pin!(previous);
    tokio::select! {
        entered = timeout(WAIT, held.entered.notified()) => entered?,
        result = &mut previous => anyhow::bail!("previous send finished before the held reply: {result:?}"),
    }
    runtime.activate(&row).await.expect("replacement activates");
    held.release.notify_one();
    assert!(matches!(previous.await?, SendOutcome::Failed { .. }));
    assert_eq!(calls.load(Ordering::Relaxed), 4);

    let next = send(sender, &row.name, destination).await?;
    assert!(
        matches!(next, SendOutcome::Sent(_)),
        "late 429 cannot hold a new adapter"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    Ok(())
}

#[tokio::test]
async fn telegram_429_reaches_only_its_channel_limiter() -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let peer_calls = Arc::clone(&calls);
    let api = Rig::serve(
        Router::new()
            .route(
                "/{bot}/getMe",
                post(|| async {
                    Json(json!({"ok": true, "result": {"id": 4207, "username": "rate_limit_bot"}}))
                }),
            )
            .route(
                "/{bot}/setWebhook",
                post(|| async { Json(json!({"ok": true, "result": true})) }),
            )
            .route(
                "/{bot}/sendMessage",
                post(move || {
                    let calls = Arc::clone(&peer_calls);
                    async move {
                        replies(
                            &calls,
                            json!({"ok": true, "result": {"message_id": 12}}),
                            true,
                        )
                    }
                }),
            ),
    )
    .await?;
    let root = format!("http://{api}");
    let rig = Rig::compose(RigOptions {
        base_url: Some("http://127.0.0.1:8".to_owned()),
        operator: Some(OperatorIoInputs {
            stt_engine: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&root, writer)
            })),
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
        }),
        ..RigOptions::default()
    })?;
    rig.seed_secret("RATE_LIMIT_TELEGRAM_BOT", "synthetic-telegram-bot")
        .await?;
    assert_feedback(
        &rig,
        &calls,
        "telegram",
        json!({
            "bot_token": "$secret:RATE_LIMIT_TELEGRAM_BOT",
        }),
        "4242",
    )
    .await
}

#[tokio::test]
async fn sms_429_reaches_only_its_channel_limiter() -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let peer_calls = Arc::clone(&calls);
    let api = Rig::serve(Router::new().route(
        "/2010-04-01/Accounts/{account}/Messages.json",
        post(move || {
            let calls = Arc::clone(&peer_calls);
            async move { replies(&calls, json!({"sid": "SM0000synthetic"}), false) }
        }),
    ))
    .await?;
    let rig = Rig::compose(RigOptions {
        endpoints: LoopbackEndpoints {
            sms: Some(api),
            ..LoopbackEndpoints::default()
        },
        base_url: Some("https://fixture.invalid".to_owned()),
        ..RigOptions::default()
    })?;
    rig.seed_secret("RATE_LIMIT_SMS_TOKEN", "synthetic-sms-token")
        .await?;
    assert_feedback(
        &rig,
        &calls,
        "sms",
        json!({
            "auth_token": "$secret:RATE_LIMIT_SMS_TOKEN",
            "account_sid": "AC00000000000000000000000000000000",
            "from_number": "+15550000001",
        }),
        "+15550000002",
    )
    .await
}
