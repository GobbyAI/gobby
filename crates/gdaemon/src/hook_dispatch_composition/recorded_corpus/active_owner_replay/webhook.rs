use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Json, Router, http::StatusCode, routing::post};
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;
use crate::hook_webhooks::HookWebhooks;

pub(super) struct NativeReplayWebhook<'a> {
    owner: HookWebhooks,
    blocking_requests: Arc<AtomicUsize>,
    server: JoinHandle<std::io::Result<()>>,
    trace: &'a Mutex<Vec<ReplayStep>>,
}

impl<'a> NativeReplayWebhook<'a> {
    pub(super) async fn start(spec: &Value, trace: &'a Mutex<Vec<ReplayStep>>) -> Result<Self> {
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", socket.local_addr()?);
        let mut endpoint = spec["endpoint"]
            .as_object()
            .context("recorded webhook endpoint")?
            .clone();
        endpoint.insert("url".into(), json!(url));
        let values = json!({
            "hook_extensions.webhooks.enabled": true,
            "hook_extensions.webhooks.endpoints": [endpoint],
        });
        let (_, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(values.as_object().context("webhook config")?.clone()),
        });
        let status =
            StatusCode::from_u16(serde_json::from_value(spec["reply"]["status"].clone())?)?;
        let reply = spec["reply"]["json"].clone();
        let blocking_requests = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&blocking_requests);
        let router = Router::new().route(
            "/",
            post(move |Json(body): Json<Value>| {
                let requests = Arc::clone(&requests);
                let reply = reply.clone();
                async move {
                    if body.get("response").is_none() {
                        requests.fetch_add(1, Ordering::Relaxed);
                    }
                    (status, Json(reply))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(socket, router).await });
        Ok(Self {
            owner: HookWebhooks::new(config),
            blocking_requests,
            server,
            trace,
        })
    }

    pub(super) fn blocking_requests(&self) -> usize {
        self.blocking_requests.load(Ordering::Relaxed)
    }
}

impl Drop for NativeReplayWebhook<'_> {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Webhooks for NativeReplayWebhook<'_> {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            let response = self.owner.blocking(event, deadline).await?;
            if response.is_some() {
                self.trace
                    .lock()
                    .unwrap()
                    .push(ReplayStep::BlockingWebhook(event.event_type));
            }
            Ok(response)
        })
    }

    fn dispatch<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            self.owner.dispatch(event, response).await?;
            if response.decision == HookDecision::Block {
                self.trace.lock().unwrap().push(ReplayStep::WebhookDispatch(
                    response.decision,
                    response.reason.clone(),
                ));
            }
            Ok(())
        })
    }

    fn close(&self, timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        self.owner.close(timeout)
    }
}
