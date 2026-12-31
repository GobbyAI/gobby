//! A6.7: Telegram store references resolve at native connect.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Json, Response};
use gobby_comms::adapter::AdapterError;
use gobby_comms::runtime::ActivationError;
use gobby_comms::telegram_adapter::TelegramAdapter;
use gobby_daemon::comms_activation::OperatorIoInputs;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::fixtures::{Rig, RigOptions, WAIT, channel};

/// An API root nothing serves: every Bot API call must travel through the configured proxy.
const UNSERVED_API_ROOT: &str = "http://127.0.0.1:9";
const BOT_TOKEN: &str = "a6-telegram-synthetic-bot-token";
const WEBHOOK_SECRET: &str = "a6-telegram-synthetic-webhook-secret";

/// One Bot API request as the loopback proxy received it.
#[derive(Clone, Debug)]
struct Call {
    authority: String,
    path: String,
    body: Value,
}

/// A loopback HTTP proxy that answers the Bot API itself, recording every call.
struct BotApiProxy {
    address: SocketAddr,
    calls: Arc<Mutex<Vec<Call>>>,
    server: tokio::task::JoinHandle<()>,
}

impl BotApiProxy {
    async fn start() -> Result<Self> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new()
            .fallback(bot_api)
            .with_state(Arc::clone(&calls));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self {
            address,
            calls,
            server,
        })
    }

    fn calls(&self, method: &str) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.path.rsplit('/').next() == Some(method))
            .cloned()
            .collect()
    }
}

impl Drop for BotApiProxy {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn bot_api(State(calls): State<Arc<Mutex<Vec<Call>>>>, uri: Uri, bytes: Bytes) -> Response {
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let call = Call {
        authority: uri.authority().map(ToString::to_string).unwrap_or_default(),
        path: uri.path().to_owned(),
        body,
    };
    let method = call.path.rsplit('/').next().unwrap_or_default().to_owned();
    calls.lock().unwrap().push(call);
    let result = match method.as_str() {
        "getMe" => json!({"id": 4207, "username": "a6_fixture_bot"}),
        _ => json!(true),
    };
    Json(json!({"ok": true, "result": result})).into_response()
}

fn telegram_channel(name: &str, webhook_secret: &str) -> gobby_comms::model::ChannelConfig {
    let mut channel = channel(
        name,
        "telegram",
        json!({
            "allow_from": ["4242"],
            "bot_token": "$secret:A6_TELEGRAM_BOT",
            "proxy_url": "$secret:A6_TELEGRAM_PROXY",
        }),
    );
    channel.webhook_secret = Some(webhook_secret.into());
    channel
}

#[tokio::test]
async fn telegram_store_references_resolve_at_native_connect() -> Result<()> {
    let proxy = BotApiProxy::start().await?;
    let rig = Rig::compose(RigOptions {
        base_url: Some("http://127.0.0.1:8".into()),
        operator: Some(OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(|writer| {
                TelegramAdapter::with_api_root(UNSERVED_API_ROOT, writer)
            })),
        }),
        ..RigOptions::default()
    })?;
    rig.seed_secret("A6_TELEGRAM_BOT", BOT_TOKEN).await?;
    rig.seed_secret("A6_TELEGRAM_PROXY", &format!("http://{}", proxy.address))
        .await?;
    rig.seed_secret("A6_TELEGRAM_HOOK", WEBHOOK_SECRET).await?;

    let resolved = telegram_channel("a6-telegram-resolved", "$secret:A6_TELEGRAM_HOOK");
    rig.seed_channel(&resolved).await?;
    let activated = timeout(WAIT, rig.activation.runtime().activate(&resolved)).await?;
    activated.expect("a Telegram channel whose credentials are store references activates");
    assert!(rig.activation.runtime().is_active("a6-telegram-resolved"));

    // The proxy reference resolved: every call reached the loopback proxy, addressed to the
    // unserved API root, with the store's bot token in its path.
    let get_me = proxy.calls("getMe");
    assert_eq!(get_me.len(), 1, "one getMe through the resolved proxy");
    assert_eq!(get_me[0].authority, "127.0.0.1:9");
    assert!(
        get_me[0].path.starts_with(&format!("/bot{BOT_TOKEN}/")),
        "the Bot API path carries the store's bot token"
    );
    let registered = proxy.calls("setWebhook");
    assert_eq!(registered.len(), 1, "one webhook registration");
    assert_eq!(
        registered[0].body["url"],
        json!("http://127.0.0.1:8/api/comms/webhooks/a6-telegram-resolved")
    );
    assert_eq!(
        registered[0].body["secret_token"],
        json!(WEBHOOK_SECRET),
        "registration carries the store value of the webhook secret"
    );

    // An unseeded webhook-secret name refuses activation before the adapter opens: no getMe.
    let unseeded = telegram_channel("a6-telegram-unseeded", "$secret:A6_TG_UNSET");
    rig.seed_channel(&unseeded).await?;
    let refused = timeout(WAIT, rig.activation.runtime().activate(&unseeded)).await?;
    assert!(
        matches!(
            refused,
            Err(ActivationError::Adapter(AdapterError::Config(_)))
        ),
        "an unresolvable webhook secret fails closed: {refused:?}"
    );
    assert!(!rig.activation.runtime().is_active("a6-telegram-unseeded"));
    assert_eq!(
        proxy.calls("getMe").len(),
        1,
        "the refused channel never opened its Bot API session"
    );
    assert_eq!(
        proxy.calls("setWebhook").len(),
        1,
        "no webhook registration for the refused channel"
    );
    Ok(())
}
