//! The live hook mailbox producer. The receipt owns delivery once its answer carries the mail.

use std::time::Instant;

use gobby_agents::messaging::Message;
use gobby_agents::messaging::mailbox::read_pending;
use gobby_core::config::exact_key_default;
use gobby_core::family::FamilyContext;
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres_pool::Pool;
use gobby_ingress::adapter_execution::OpenHookAdmission;
use gobby_ingress::adapters::capabilities::{
    hook_allows_before_model_mailbox, hook_supports_model_context,
};
use gobby_ingress::envelope::truthy as python_truthy;
use gobby_ingress::handlers::agent::grok_pending::{
    PendingComponent,
    owner::{GrokPendingOwner, mailbox_component_id},
};
use gobby_ingress::handlers::agent::messages::{
    PendingMessageReservation, PendingMessageReservations,
};
use gobby_ingress::handlers::enrichment::SessionRefRead;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::front_door::worker_admission::{AdmissionHandle, AdmissionState};
use crate::hook_handlers::agent::is_help_prompt;

const PART: &str = "pending_messages";

#[cfg(test)]
mod tests;

struct Limits {
    aggregate: usize,
    inline: usize,
    grok_selection: usize,
}

impl Limits {
    fn read(context: &FamilyContext) -> Option<Self> {
        let epoch = context.config_epoch();
        let positive = |key| {
            let value = epoch
                .active_values
                .get(key)
                .or_else(|| exact_key_default(key))?;
            usize::try_from(value.as_u64()?)
                .ok()
                .filter(|value| *value > 0)
        };
        Some(Self {
            aggregate: positive("hooks.pending_message_context_budget")?,
            inline: positive("hooks.pending_message_inline_limit")?,
            grok_selection: positive("hooks.grok_pending_message_selection")?,
        })
    }
}

pub(super) fn open(context: &FamilyContext) -> bool {
    let watch = context.extension::<AdmissionHandle>();
    match (OpenHookAdmission::current(), watch) {
        (Some(OpenHookAdmission::Ungated), None) => true,
        (Some(OpenHookAdmission::Generation(generation)), Some(watch)) => {
            let snapshot = watch.snapshot();
            snapshot.generation == generation && snapshot.state == AdmissionState::Open
        }
        _ => false,
    }
}

fn eligible(event: &HookEvent) -> bool {
    if event.event_type == HookEventType::BeforeModel {
        return hook_allows_before_model_mailbox(
            event.source.as_str(),
            event.metadata.get("_native_hook_type"),
        );
    }
    let grok = event.source == SessionSource::Grok;
    matches!(
        event.event_type,
        HookEventType::BeforeAgent | HookEventType::BeforeTool | HookEventType::AfterTool
    ) && !(event.source == SessionSource::Claude
        && event
            .data
            .get("agent_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty()))
        && !(event.event_type == HookEventType::BeforeAgent
            && event
                .data
                .get("prompt")
                .and_then(Value::as_str)
                .is_some_and(is_help_prompt))
        && (grok
            || hook_supports_model_context(
                event.source.as_str(),
                event.event_type.as_str(),
                &Value::Object(event.metadata.clone()),
            ))
}

pub(super) struct Delivery<'a> {
    book: &'a PendingMessageReservations,
    session: String,
    reservation: PendingMessageReservation,
    ids: Vec<String>,
    context: String,
    grok_ids: Vec<String>,
    receipted: bool,
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        let release = self
            .reservation
            .message_ids
            .iter()
            .filter(|id| !self.receipted || !self.ids.contains(id))
            .cloned()
            .collect::<Vec<_>>();
        if let Err(error) = self
            .book
            .release(&self.session, &self.reservation, &release)
        {
            tracing::warn!(
                target: "gobby.hooks",
                parent: None,
                reservation_token = self.reservation.token,
                session_id = %self.session,
                %error,
                "Native hook mailbox reservation release failed. Hold remains until daemon restart"
            );
        }
    }
}

impl<'a> Delivery<'a> {
    pub(super) async fn prepare(
        context: &FamilyContext,
        pool: &Pool,
        book: &'a PendingMessageReservations,
        refs: &dyn SessionRefRead,
        hub: Uuid,
        session: Uuid,
        event: &HookEvent,
    ) -> Option<Self> {
        if !eligible(event) || !open(context) {
            return None;
        }
        let limits = Limits::read(context)?;
        let messages = read_pending(pool, session).await.ok()?;
        if messages.is_empty() || !open(context) {
            return None;
        }
        let session_id = session;
        let session = session.to_string();
        let grok = event.source == SessionSource::Grok;
        let ids = messages
            .iter()
            .map(|message| message.id.to_string())
            .collect::<Vec<_>>();
        let reservation = book.reserve(&session, &ids, Instant::now()).ok()?;
        let mut delivery = Self {
            book,
            session,
            reservation,
            ids: Vec::new(),
            context: String::new(),
            grok_ids: Vec::new(),
            receipted: false,
        };
        let system = system_session_id(hub);
        let mut chars = 0;
        let mut previous = None;
        let mut components = Vec::new();
        for (message, id) in messages.iter().zip(ids) {
            if !delivery.reservation.message_ids.contains(&id) {
                continue;
            }
            let kind = if message.message_type.is_empty() {
                "message"
            } else {
                &message.message_type
            };
            let line = render_line(message, &id, kind, system, refs, limits.inline).await;
            if grok {
                let text = format!("{}\n{line}", group(kind));
                chars += text.chars().count() + usize::from(!components.is_empty()) * 2;
                if chars > limits.aggregate {
                    break;
                }
                components.push(PendingComponent {
                    id: mailbox_component_id(&id),
                    text,
                    message_ids: vec![id],
                    parts: Vec::new(),
                    staged_effects: Map::new(),
                    plan_directive: None,
                });
                if components.len() == limits.grok_selection {
                    break;
                }
                continue;
            }
            let addition = if previous == Some(kind) {
                format!("\n{line}")
            } else {
                let separator = if delivery.context.is_empty() {
                    ""
                } else {
                    "\n\n"
                };
                format!("{separator}{}\n{line}", group(kind))
            };
            chars += addition.chars().count();
            if chars > limits.aggregate {
                break;
            }
            delivery.context.push_str(&addition);
            delivery.ids.push(id);
            previous = Some(kind);
        }
        if !components.is_empty() && open(context) {
            let selected = GrokPendingOwner::new(pool)
                .enqueue_mailbox(session_id, components, limits.grok_selection, &|| {
                    open(context)
                })
                .await
                .ok()?;
            if event.event_type == HookEventType::BeforeTool {
                for component in selected {
                    if !delivery.context.is_empty() {
                        delivery.context.push_str("\n\n");
                    }
                    delivery.context.push_str(&component.text);
                    delivery.ids.extend(component.message_ids);
                    delivery.grok_ids.push(component.id);
                }
            }
        }
        (!delivery.ids.is_empty() && open(context)).then_some(delivery)
    }

    pub(super) fn add_to(&self, response: &mut HookResponse) {
        response.add_context([(PART.into(), self.context.clone())], true);
    }

    pub(super) fn appeared_in(&self, source: SessionSource, response: &Map<String, Value>) -> bool {
        if source == SessionSource::Agy {
            return response
                .get("injectSteps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|step| step.get("ephemeralMessage").and_then(Value::as_str))
                .any(|text| text.contains(&self.context));
        }
        response
            .get("hookSpecificOutput")
            .and_then(|output| output.get("additionalContext"))
            .or_else(|| response.get("additionalContext"))
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains(&self.context))
    }

    pub(super) fn effects(&self) -> StagedEffects {
        StagedEffects {
            pending_message_ids: Some(json!(self.ids)),
            pending_message_session_id: Some(json!(self.session)),
            grok_context_ids: (!self.grok_ids.is_empty()).then(|| json!(self.grok_ids)),
            ..StagedEffects::default()
        }
    }

    pub(super) fn pin(&self) -> bool {
        self.book
            .pin(&self.session, &self.reservation, &self.ids, Instant::now())
            == Ok(true)
    }

    pub(super) fn keep_for_receipt(&mut self) {
        self.receipted = self
            .book
            .restore_expiry(&self.session, &self.reservation, &self.ids, Instant::now())
            .is_ok();
    }
}

fn group(kind: &str) -> &'static str {
    match kind {
        "web_chat" => "[Pending messages from web chat user]:",
        "command_result" => "[Pending command results]:",
        "completion_notification" => "[Pending completion notifications]:",
        "telegram_message" => "[Pending Telegram messages]:",
        _ => "[Pending P2P messages from other sessions]:",
    }
}

async fn render_line(
    message: &Message,
    id: &str,
    kind: &str,
    system: Uuid,
    refs: &dyn SessionRefRead,
    inline_limit: usize,
) -> String {
    let priority = match message.priority.as_str() {
        "" | "normal" => String::new(),
        "urgent" => "[URGENT] ".to_owned(),
        priority => format!("[PRIORITY: {}] ", priority.to_uppercase()),
    };
    let metadata = message.metadata.as_ref().and_then(Value::as_object);
    let telegram = (kind == "telegram_message" && message.from_session == system)
        .then_some(metadata)
        .flatten();
    let sender_id = message.from_session.to_string();
    let self_origin = message.from_session == message.to_session;
    let sender = if let Some(telegram) = telegram {
        match telegram
            .get("sender_username")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        {
            Some(name) => format!("Telegram @{name}: "),
            None => "Telegram: ".to_owned(),
        }
    } else if self_origin {
        String::new()
    } else {
        let reference = refs.session_ref(&sender_id).await;
        format!("Session {}: ", reference.as_deref().unwrap_or(&sender_id))
    };
    let guidance = telegram.map_or_else(String::new, telegram_guidance);
    let chars = message.content.chars().count();
    if chars > inline_limit {
        return format!(
            "- {priority}{sender}{}-character message; retrieve with gobby-agents:get_inter_session_message(message_id=\"{id}\").{guidance}",
            grouped_decimal(chars)
        );
    }
    let mut fields = vec![format!("message_id={id}"), format!("type={kind}")];
    if telegram.is_none() && !self_origin {
        fields.push(format!("from_session={sender_id}"));
    }
    if let Some(metadata) = metadata {
        for key in ["run_id", "task_id", "completion_id"] {
            if let Some(value) = metadata.get(key).filter(|value| python_truthy(value)) {
                fields.push(format!(
                    "{key}={}",
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned)
                ));
            }
        }
        if let Some(attachments) = metadata.get("attachments").and_then(Value::as_array) {
            fields.extend(
                attachments
                    .iter()
                    .filter_map(|entry| entry.get("local_path").and_then(Value::as_str))
                    .filter(|path| !path.is_empty())
                    .map(|path| format!("attachment={path}")),
            );
        }
        if ["signoff_message", "signoff"]
            .iter()
            .any(|key| metadata.get(*key).is_some_and(python_truthy))
        {
            fields.push("signoff=true".into());
        }
    }
    format!(
        "- {priority}{sender}{} ({}){guidance}",
        message.content,
        fields.join(", ")
    )
}

fn telegram_guidance(metadata: &Map<String, Value>) -> String {
    if metadata.get("operator_comms") == Some(&Value::Bool(true)) {
        return " This session is attached to this Telegram conversation: type your reply normally and it is mirrored there automatically. Do not also send it with gobby-agents:send_message.".into();
    }
    let target = metadata
        .get("channel")
        .and_then(Value::as_str)
        .filter(|channel| !channel.is_empty())
        .map(|channel| format!("(channel=\"{channel}\")"))
        .unwrap_or_default();
    format!(
        " This session is not attached to this Telegram conversation, so typed text is not mirrored there; reply with gobby-communications:send_message{target}."
    )
}

fn grouped_decimal(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.bytes().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(char::from(digit));
    }
    grouped
}
