//! Dormant webhook adapter for the native hook pipeline.

use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use gobby_core::{
    family::ConfigEpoch,
    route_family::BoxFut,
    webhook_transport::{
        Resolution, Resolver, WebhookError, WebhookRequest, WebhookResponse, WebhookTransport,
    },
};
use gobby_ingress::pipeline::{DispatchError, ordering::Webhooks};
use gobby_workflows::{
    definitions::{ElicitationAction, PermissionDecision},
    event::{HookDecision, HookEvent, HookResponse},
};
use regex::{Captures, Regex};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{
    sync::{Mutex, watch},
    task::JoinSet,
};

const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const AGGREGATE_DEADLINE: &str = "Aggregate blocking deadline exceeded";

pub struct HookWebhooks {
    config: watch::Receiver<ConfigEpoch>,
    observers: Mutex<Option<JoinSet<()>>>,
}

impl HookWebhooks {
    pub fn new(config: watch::Receiver<ConfigEpoch>) -> Self {
        Self {
            config,
            observers: Mutex::new(Some(JoinSet::new())),
        }
    }

    fn endpoints(&self, event_type: &str, blocking: bool) -> Vec<Endpoint> {
        let values = {
            let epoch = self.config.borrow();
            if epoch.revision == 0 {
                return Vec::new();
            }
            Arc::clone(&epoch.active_values)
        };
        match values
            .get("hook_extensions.webhooks.enabled")
            .and_then(Value::as_bool)
        {
            Some(false) => return Vec::new(),
            None if values.contains_key("hook_extensions.webhooks.enabled") => {
                tracing::warn!(target: "gobby.hooks.webhooks", "Invalid active webhook enablement");
                return Vec::new();
            }
            _ => {}
        }
        let Some(endpoints) = values.get("hook_extensions.webhooks.endpoints") else {
            return Vec::new();
        };
        match Vec::<Endpoint>::deserialize(endpoints) {
            Ok(mut endpoints) => {
                endpoints.retain(|endpoint| {
                    endpoint.enabled
                        && endpoint.can_block == blocking
                        && endpoint.matches(event_type)
                });
                endpoints
            }
            Err(_) => {
                tracing::warn!(target: "gobby.hooks.webhooks", "Invalid active webhook endpoints");
                Vec::new()
            }
        }
    }
}

impl Webhooks for HookWebhooks {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            if self.observers.lock().await.is_none() {
                return Ok(None);
            }
            let event_type = event.event_type.as_str();
            let endpoints = self.endpoints(event_type, true);
            if endpoints.is_empty() {
                return Ok(None);
            }
            let body = payload(event, None);
            let mut denial = None;
            for endpoint in endpoints {
                let reason = if Instant::now() >= deadline {
                    endpoint.fail_closed.then(|| AGGREGATE_DEADLINE.to_owned())
                } else {
                    match tokio::time::timeout_at(
                        deadline.into(),
                        endpoint.deliver(event_type, &body),
                    )
                    .await
                    {
                        Ok(Ok(reply)) => endpoint.denial(reply, event_type),
                        Ok(Err(error)) => endpoint.failure(error),
                        Err(_) => endpoint.failure(AGGREGATE_DEADLINE),
                    }
                };
                // All matching endpoints receive the event in configuration order.
                denial = denial.or(reason);
            }
            Ok(denial.map(|reason| HookResponse {
                decision: HookDecision::Block,
                reason: Some(reason),
                ..HookResponse::default()
            }))
        })
    }

    fn dispatch<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            let event_type = event.event_type.as_str();
            let endpoints = self.endpoints(event_type, false);
            if endpoints.is_empty() {
                return Ok(());
            }
            let body: Arc<str> = payload(event, Some(response)).into();
            if let Some(observers) = self.observers.lock().await.as_mut() {
                while observers.try_join_next().is_some() {}
                for endpoint in endpoints {
                    let body = Arc::clone(&body);
                    observers.spawn(async move {
                        match endpoint.deliver(event_type, &body).await {
                            Ok(reply) if !(200..300).contains(&reply.status) => {
                                endpoint.failure(format_args!("HTTP {}", reply.status));
                            }
                            Err(error) => {
                                endpoint.failure(error);
                            }
                            Ok(_) => {}
                        }
                    });
                }
            }
            Ok(())
        })
    }

    fn close(&self, timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async move {
            let observers = self.observers.lock().await.take();
            if let Some(mut observers) = observers {
                // Dropping the set aborts deliveries still running when the drain expires.
                let _ = tokio::time::timeout(timeout, async {
                    while observers.join_next().await.is_some() {}
                })
                .await;
            }
            Ok(())
        })
    }
}

#[derive(Deserialize)]
struct Endpoint {
    url: String,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    timeout: f64,
    #[serde(default = "default_retry_count")]
    retry_count: usize,
    #[serde(default = "default_retry_delay")]
    retry_delay: f64,
    #[serde(default)]
    can_block: bool,
    #[serde(default)]
    fail_closed: bool,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

fn default_timeout() -> f64 {
    10.0
}
fn default_retry_count() -> usize {
    3
}
fn default_retry_delay() -> f64 {
    1.0
}
fn enabled_by_default() -> bool {
    true
}

impl Endpoint {
    fn matches(&self, event_type: &str) -> bool {
        self.events.is_empty()
            || self
                .events
                .iter()
                .any(|event| event.replace('-', "_").eq_ignore_ascii_case(event_type))
    }

    async fn deliver(&self, event_type: &str, body: &str) -> Result<WebhookResponse, WebhookError> {
        if !(1.0..=60.0).contains(&self.timeout)
            || !(0.1..=30.0).contains(&self.retry_delay)
            || self.retry_count > 10
        {
            return Err(WebhookError::InvalidRequest);
        }
        let timeout = Duration::from_secs_f64(self.timeout);
        let mut headers = BTreeMap::from([
            ("content-type".to_owned(), "application/json".to_owned()),
            ("user-agent".to_owned(), "Gobby-Webhook/1.0".to_owned()),
            ("x-gobby-event".to_owned(), event_type.to_owned()),
        ]);
        headers.extend(
            self.headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), expand_env(value))),
        );
        let headers: Vec<_> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        WebhookTransport {
            resolver: &DnsResolver,
        }
        .execute(WebhookRequest {
            url: &expand_env(&self.url),
            method: "POST",
            headers: &headers,
            body: Some(body.as_bytes()),
            // Destinations come from active operator configuration, which permits local receivers.
            allow_private_addresses: true,
            max_response_bytes: MAX_RESPONSE_BYTES,
            max_attempts: self.retry_count + 1,
            attempt_timeout: timeout,
            total_timeout: timeout,
            retry_delay: Duration::from_secs_f64(self.retry_delay),
        })
        .await
    }

    fn failure(&self, error: impl std::fmt::Display) -> Option<String> {
        tracing::warn!(target: "gobby.hooks.webhooks", %error, "Hook webhook delivery failed");
        (self.can_block && self.fail_closed).then(|| error.to_string())
    }

    fn denial(&self, reply: WebhookResponse, event_type: &str) -> Option<String> {
        let body = serde_json::from_slice::<Value>(&reply.body).ok();
        let reason = body
            .as_ref()
            .and_then(|value| value.get("reason"))
            .and_then(Value::as_str);
        let resolve_reason = |reason: &str| match reason.trim() {
            "" => format!(
                "Blocking webhook denied {event_type} without providing a reason. Inspect webhook responses for the blocking endpoint."
            ),
            reason => reason.to_owned(),
        };
        if !(200..300).contains(&reply.status) {
            return self
                .failure(format_args!("HTTP {}", reply.status))
                .map(|failure| reason.map_or(failure, resolve_reason));
        }
        let decision = body
            .as_ref()
            .and_then(|value| value.get("decision"))
            .and_then(Value::as_str);
        matches!(decision, Some("deny" | "block"))
            .then(|| resolve_reason(reason.unwrap_or_default()))
    }
}

pub(crate) struct DnsResolver;

impl Resolver for DnsResolver {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> Resolution<'a> {
        Box::pin(async move { Ok(tokio::net::lookup_host((host, port)).await?.collect()) })
    }
}

fn expand_env(value: &str) -> String {
    // Webhook config preserves an unresolved placeholder and expands its neighbors.
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}")
            .expect("valid environment variable pattern")
    });
    PATTERN
        .replace_all(value, |captures: &Captures<'_>| {
            std::env::var(&captures[1])
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| {
                    captures
                        .get(2)
                        .unwrap_or_else(|| captures.get(0).expect("whole match"))
                        .as_str()
                        .to_owned()
                })
        })
        .into_owned()
}

fn timestamp(at: OffsetDateTime) -> String {
    let fraction = match at.microsecond() {
        0 => String::new(),
        micros => format!(".{micros:06}"),
    };
    let offset = at.offset();
    let sign = if offset.is_negative() { '-' } else { '+' };
    let seconds = match offset.seconds_past_minute().unsigned_abs() {
        0 => String::new(),
        seconds => format!(":{seconds:02}"),
    };
    format!(
        "{}T{:02}:{:02}:{:02}{fraction}{sign}{:02}:{:02}{seconds}",
        at.date(),
        at.hour(),
        at.minute(),
        at.second(),
        offset.whole_hours().unsigned_abs(),
        offset.minutes_past_hour().unsigned_abs(),
    )
}

fn payload(event: &HookEvent, response: Option<&HookResponse>) -> String {
    let mut payload = json!({
        "event_type": event.event_type.as_str(),
        "session_id": event.session_id,
        "source": event.source.as_str(),
        "timestamp": timestamp(event.timestamp),
        "data": event.data,
        "machine_id": event.machine_id,
        "cwd": event.cwd,
        "project_id": event.project_id,
        "task_id": event.task_id,
        "metadata": event.metadata,
    });
    if let Some(response) = response {
        payload["response"] = json!({
            "decision": response.decision.as_str(),
            "context": response.context,
            "system_message": response.system_message,
            "reason": response.reason,
            "display_content": response.display_content,
            "modified_input": response.modified_input,
            "auto_approve": response.auto_approve,
            "permission_decision": response.permission_decision.map(|decision| match decision {
                PermissionDecision::Allow => "allow",
                PermissionDecision::Deny => "deny",
            }),
            "updated_permissions": response.updated_permissions,
            "retry": response.retry,
            "watch_paths": response.watch_paths,
            "worktree_path": response.worktree_path,
            "elicitation_action": response.elicitation_action.map(|action| match action {
                ElicitationAction::Accept => "accept",
                ElicitationAction::Decline => "decline",
                ElicitationAction::Cancel => "cancel",
            }),
            "elicitation_content": response.elicitation_content,
            "elicitation_error": response.elicitation_error,
            "modify_args": response.modify_args,
            "trigger_action": response.trigger_action,
            "metadata": response.metadata,
            "context_parts": response.context_parts,
        });
    }
    payload.to_string()
}
