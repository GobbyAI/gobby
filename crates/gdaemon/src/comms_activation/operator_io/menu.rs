//! The operator's agent menu: the typed `/agent`, its pages, and the choice of a seat (Python's
//! `_send_agent_menu` and `_handle_agent_target_callback` in
//! `src/gobby/communications/telegram_actions.py`).
//!
//! Every command and press runs under the lease it started under, so one that outlives its
//! lease sends nothing and changes no target. Log lines carry kinds only, never a label or a
//! chat id.

use std::collections::HashMap;
use std::sync::Arc;

use gobby_comms::attachments::{BindingError, Refusal};
use gobby_comms::inbound::is_agent_control;
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::polling::SinkError;
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::store::{self, StoreError};
use gobby_comms::telegram_decisions::{ChunkRecorder, StoredEdit};
use gobby_comms::telegram_fallback::FallbackComms;
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::store::{ADMITTED, ProjectSessions};
use super::{
    NativeOperator, Outgoing, operator_project, operator_scope, source_matches, value_uuid,
};
use crate::comms_activation::telegram::sender_label::{self, Seat};

const AGENT_TARGET: &str = "agent_target";
const NOT_AUTHORIZED: &str = "Agent controls require an authorized private chat.";
const NOT_RUNNING: &str = "This agent is no longer running.";
const PAGE_SIZE: usize = 14;
const SEAT_LIMIT: usize = 1000;
/// The longest label of a button, and how much of a name it keeps when a number follows.
const LABEL_CHARS: usize = 46;
const STEM_CHARS: usize = 42;

pub(in crate::comms_activation) fn is_agent_menu(
    channel: &ChannelConfig,
    row: &CommsMessage,
) -> bool {
    channel.channel_type == "telegram"
        && operator_project(channel).is_some()
        && row.content_type == "callback"
        && row.metadata_json["callback_action"] == AGENT_TARGET
}

pub(in crate::comms_activation) fn is_agent_command(
    channel: &ChannelConfig,
    row: &CommsMessage,
) -> bool {
    channel.channel_type == "telegram"
        && !matches!(row.content_type.as_str(), "callback" | "reaction")
        && is_agent_control(&row.content)
}

/// What a pressed button asks for.
enum Press {
    Page(i64),
    Choose { target: Uuid, page: i64 },
}

impl Press {
    fn parse(content: &str, channel: Uuid) -> Option<Self> {
        let choice = serde_json::from_str::<Value>(content).ok()?;
        if value_uuid(&choice["channel_id"]) != Some(channel) {
            return None;
        }
        let page = page_number(&choice["page"]);
        match choice["op"].as_str()? {
            "page" => page.map(Self::Page),
            "set" => Some(Self::Choose {
                target: value_uuid(&choice["session_id"])?,
                page: page.unwrap_or(0),
            }),
            _ => None,
        }
    }
}

/// A whole number of any size; the menu bounds it.
fn page_number(value: &Value) -> Option<i64> {
    value.as_i64().or(value.as_u64().map(|_| i64::MAX))
}

struct Menu {
    text: String,
    /// `None` when there is nothing to press.
    keyboard: Option<Value>,
}

impl Menu {
    fn new(mut seats: Vec<Seat>, current: Option<Uuid>, channel: Uuid, page: i64) -> Self {
        if seats.is_empty() {
            return Self {
                text: "No agents are running.".into(),
                keyboard: None,
            };
        }
        seats.sort_by_cached_key(|seat| (seat.name.to_lowercase(), seat.id));
        let labels = labels(&seats);
        let last = (seats.len() - 1) / PAGE_SIZE;
        let page = usize::try_from(page.max(0)).map_or(last, |page| page.min(last));
        let entries: Vec<_> = seats.iter().zip(&labels).collect();
        let buttons: Vec<Value> = entries
            .iter()
            .skip(page * PAGE_SIZE)
            .take(PAGE_SIZE)
            .map(|(seat, label)| {
                let mark = if current == Some(seat.id) { "✓ " } else { "" };
                let value = json!({
                    "op": "set",
                    "channel_id": channel,
                    "session_id": seat.id,
                    "page": page,
                });
                button(&format!("{mark}{label}"), &value)
            })
            .collect();
        let mut rows: Vec<Value> = buttons.chunks(2).map(|row| json!(row)).collect();
        let turn = |text, page: usize| {
            let value = json!({"op": "page", "channel_id": channel, "page": page});
            button(text, &value)
        };
        let mut turns = Vec::new();
        if page > 0 {
            turns.push(turn("Previous", page - 1));
        }
        if page < last {
            turns.push(turn("Next", page + 1));
        }
        if !turns.is_empty() {
            rows.push(json!(turns));
        }
        let holder = entries
            .iter()
            .find(|(seat, _)| current == Some(seat.id))
            .map_or_else(|| "None".to_owned(), |(_, label)| plain(label));
        Self {
            text: format!("Active agent: {holder}\nChoose an agent:"),
            keyboard: Some(json!(rows)),
        }
    }
}

fn button(text: &str, value: &Value) -> Value {
    json!({"text": text, "value": value.to_string()})
}

/// Bounded labels that differ across all pages: a long or repeated name gets its session's
/// number (Python's `agent_menu_labels`).
fn labels(seats: &[Seat]) -> Vec<String> {
    let stem = |seat: &Seat| seat.name.chars().take(STEM_CHARS).collect::<String>();
    let mut uses = HashMap::<String, usize>::new();
    for seat in seats {
        *uses.entry(stem(seat).to_lowercase()).or_default() += 1;
    }
    seats
        .iter()
        .map(|seat| {
            let stem = stem(seat);
            if uses[&stem.to_lowercase()] == 1 && seat.name.chars().count() <= LABEL_CHARS {
                return seat.name.clone();
            }
            let suffix = seat.number.map_or_else(
                || format!(" #{}", &seat.id.to_string()[..8]),
                |number| format!(" #{number}"),
            );
            let room = LABEL_CHARS - suffix.len();
            let stem: String = stem.chars().take(room).collect();
            format!("{}{suffix}", stem.trim_end())
        })
        .collect()
}

/// `name` escaped, so the Markdown renderer shows it as it is.
fn plain(name: &str) -> String {
    let mut text = String::with_capacity(name.len());
    for character in name.chars() {
        if matches!(character, '\\' | '`' | '*' | '_' | '[') {
            text.push('\\');
        }
        text.push(character);
    }
    text
}

/// Whether `row` came from the operator `sender` in their own direct chat.
fn in_operator_dm(row: &CommsMessage, sender: &str) -> bool {
    let metadata = &row.metadata_json;
    metadata["chat_id"].as_str() == Some(sender)
        && metadata["external_user_id"].as_str() == Some(sender)
        && metadata["conversation_type"] == "private"
        && row.platform_thread_id.is_none()
}

fn destination(chat: &str) -> Map<String, Value> {
    Map::from_iter([("platform_destination".into(), json!(chat))])
}

/// A menu always fits one message, so an edit adds no chunk to record.
struct OneChunk;

impl ChunkRecorder for OneChunk {
    fn record(&self, _: Vec<String>) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }
}

impl NativeOperator {
    fn lease(&self) -> FenceCapture {
        let pool = &self.store.pool;
        FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence())
    }

    /// Answers a typed `/agent` with the menu, or says why the sender gets none.
    pub(in crate::comms_activation) async fn agent_command(
        &self,
        channel: &ChannelConfig,
        row: &CommsMessage,
    ) {
        let selected = self.store.select(channel.id);
        let Some(selected) = selected.filter(|entry| entry.config.name == channel.name) else {
            return;
        };
        let Some(chat) = row.metadata_json["chat_id"].as_str() else {
            return;
        };
        let answer = async {
            let scope = operator_scope(channel).filter(|(_, sender)| in_operator_dm(row, sender));
            let Some((project, _)) = scope else {
                let mut metadata = destination(chat);
                if let Some(thread) = &row.platform_thread_id {
                    metadata.insert("thread_id".into(), json!(thread));
                }
                return self.send(&selected, NOT_AUTHORIZED, metadata).await;
            };
            let menu = self.menu(channel.id, project, chat, 0).await?;
            self.send_menu(&selected, project, chat, &menu).await
        };
        let answer = async {
            if answer.await.is_err() {
                self.undelivered(&selected, chat).await;
            }
        };
        self.lease().scope(answer).await;
    }

    /// Settles a press on a menu, or with `commit` carries out the press its settle admitted.
    pub(in crate::comms_activation) async fn agent_menu(
        &self,
        channel: &ChannelConfig,
        row: &CommsMessage,
        commit: bool,
    ) -> Result<bool, SinkError> {
        // A commit keeps the selection and lease its settle admitted; it never selects again.
        let admitted = if commit {
            self.settled.take(row.id)
        } else {
            let selected = self.store.select(channel.id);
            selected.map(|selected| (selected, self.lease()))
        };
        let Some((selected, lease)) = admitted.filter(|(entry, _)| {
            entry.config.name == channel.name && channel.channel_type == "telegram"
        }) else {
            return Ok(false);
        };
        let press = self.press(channel, row, selected, lease.clone(), commit);
        lease.scope(press).await
    }

    async fn press(
        &self,
        channel: &ChannelConfig,
        row: &CommsMessage,
        selected: ActiveChannel,
        lease: FenceCapture,
        commit: bool,
    ) -> Result<bool, SinkError> {
        let Some((project, chat)) = operator_scope(channel) else {
            return Ok(false);
        };
        let chat = chat.as_str();
        let metadata = &row.metadata_json;
        if !in_operator_dm(row, chat)
            || metadata["callback_status"] != "ok"
            || value_uuid(&metadata["callback_project_id"]) != Some(project)
        {
            return Ok(false);
        }
        let Some(source) = value_uuid(&metadata["callback_source_id"]) else {
            return Ok(false);
        };
        let source = store::get_message(&self.store.pool, source).await?;
        let Some(source) = source.filter(|source| {
            let known_id = metadata["callback_source_message_id"]
                .as_str()
                .unwrap_or_default();
            source_matches(source, channel.id, chat, known_id)
                && source.metadata_json["callback_action"] == AGENT_TARGET
                && value_uuid(&source.metadata_json["agent_channel_id"]) == Some(channel.id)
        }) else {
            return self
                .menu_refusal(&selected, chat, "This agent menu is invalid.")
                .await;
        };
        let Some(press) = Press::parse(&row.content, channel.id) else {
            return self
                .menu_refusal(&selected, chat, "This agent choice is invalid.")
                .await;
        };
        if let Press::Choose { target, .. } = press {
            let scope = ProjectSessions {
                store: &self.store,
                project,
            };
            let running = match scope.session(target).await? {
                Some(session) => scope.eligible(&session, false).await?,
                None => false,
            };
            if !running {
                return self.menu_refusal(&selected, chat, NOT_RUNNING).await;
            }
        }
        if !commit {
            self.settled.keep(row.id, selected, lease);
            return Ok(true);
        }
        if !self.current(&selected) {
            return Ok(false);
        }
        let (target, page) = match press {
            Press::Page(page) => {
                let turned = self.refresh(&selected, &source, project, chat, page).await;
                if turned.is_err() {
                    self.undelivered(&selected, chat).await;
                }
                return Ok(true);
            }
            Press::Choose { target, page } => (target, page),
        };
        let conversation = format!("dm:{chat}");
        let switch =
            self.bindings
                .switch_conversation(&channel.name, channel.id, &conversation, target);
        if let Err(error) = ADMITTED.scope(selected.clone(), switch).await {
            let reason = match error {
                BindingError::Refused(Refusal::SessionAttachedElsewhere) => {
                    "This agent is attached to another chat."
                }
                _ => "This agent choice could not be saved.",
            };
            return self.menu_refusal(&selected, chat, reason).await;
        }
        self.confirm(&selected, &source, project, target, page)
            .await;
        Ok(true)
    }

    /// Shows the saved choice on the pressed menu, or on a new one, and says which seat has it.
    async fn confirm(
        &self,
        selected: &ActiveChannel,
        source: &CommsMessage,
        project: Uuid,
        target: Uuid,
        page: i64,
    ) {
        let Some(chat) = source.metadata_json["platform_destination"].as_str() else {
            return;
        };
        let refreshed = self.refresh(selected, source, project, chat, page).await;
        let note = if refreshed.is_ok() {
            ""
        } else {
            let replaced = async {
                let menu = self.menu(selected.config.id, project, chat, page).await?;
                self.send_menu(selected, project, chat, &menu).await
            };
            match replaced.await {
                Ok(()) => ". A new menu was sent because the old one could not refresh.",
                Err(_) => ". Menu could not refresh; run /agent.",
            }
        };
        let seat = sender_label::seats(&self.store.pool, &[target]).await;
        let name = seat
            .ok()
            .and_then(|mut seats| seats.pop())
            .map_or_else(|| target.to_string(), |seat| plain(&seat.name));
        let answer = format!("Active agent: {name}{note}");
        if self
            .send(selected, &answer, destination(chat))
            .await
            .is_err()
        {
            tracing::warn!(
                error_kind = "send",
                "an agent choice was saved but not confirmed"
            );
        }
    }

    /// The menu of the project's eligible live seats for the direct conversation of `chat`.
    async fn menu(
        &self,
        channel: Uuid,
        project: Uuid,
        chat: &str,
        page: i64,
    ) -> Result<Menu, SinkError> {
        let scope = ProjectSessions {
            store: &self.store,
            project,
        };
        let mut eligible = Vec::new();
        for session in scope.live_sessions(SEAT_LIMIT).await? {
            if scope.eligible(&session, false).await? {
                eligible.push(session.id);
            }
        }
        let seats = sender_label::seats(&self.store.pool, &eligible).await?;
        let current = self
            .attached_session(channel, &format!("dm:{chat}"))
            .await?;
        Ok(Menu::new(seats, current, channel, page))
    }

    async fn send_menu(
        &self,
        selected: &ActiveChannel,
        project: Uuid,
        chat: &str,
        menu: &Menu,
    ) -> Result<(), SinkError> {
        let mut metadata = destination(chat);
        metadata.insert("callback_action".into(), json!(AGENT_TARGET));
        metadata.insert("agent_channel_id".into(), json!(selected.config.id));
        metadata.insert("callback_project_id".into(), json!(project));
        if let Some(keyboard) = &menu.keyboard {
            metadata.insert("inline_keyboard".into(), keyboard.clone());
        }
        self.send(selected, &menu.text, metadata).await
    }

    /// Rewrites the pressed menu in place.
    async fn refresh(
        &self,
        selected: &ActiveChannel,
        source: &CommsMessage,
        project: Uuid,
        chat: &str,
        page: i64,
    ) -> Result<(), SinkError> {
        let menu = self.menu(selected.config.id, project, chat, page).await?;
        let edit = StoredEdit {
            source,
            content: &menu.text,
            chat_id: chat,
            sender_label: None,
            inline_keyboard: menu.keyboard.as_ref(),
            callback_generation: 0,
            record_chunk_ids: &OneChunk,
        };
        if self.store.sender.edit(selected, edit).await {
            Ok(())
        } else {
            Err("the agent menu was not refreshed".into())
        }
    }

    async fn send(
        &self,
        selected: &ActiveChannel,
        text: &str,
        metadata: Map<String, Value>,
    ) -> Result<(), SinkError> {
        let outgoing = Outgoing::text(text, None, metadata, None);
        match self.store.sender.deliver(selected.clone(), outgoing).await {
            Ok(message) if message.status == "sent" => Ok(()),
            _ => Err("the agent menu answer was not sent".into()),
        }
    }

    /// The last word on an action whose answer failed; it may fail the same way.
    async fn undelivered(&self, selected: &ActiveChannel, chat: &str) {
        tracing::warn!(error_kind = "menu", "an agent menu action was not answered");
        let text = "The action could not be delivered.";
        let _ = self.send(selected, text, destination(chat)).await;
    }

    /// Drops whatever the press `row` settled under; its inbound batch has ended.
    pub(in crate::comms_activation) fn release_press(&self, row: Uuid) {
        drop(self.settled.take(row));
    }

    fn current(&self, selected: &ActiveChannel) -> bool {
        self.store
            .view
            .active_channel(&selected.config.name)
            .is_some_and(|active| {
                active.config.id == selected.config.id
                    && Arc::ptr_eq(&active.adapter, &selected.adapter)
            })
    }

    async fn menu_refusal(
        &self,
        selected: &ActiveChannel,
        chat: &str,
        reason: &str,
    ) -> Result<bool, SinkError> {
        if self.current(selected) {
            let outgoing = Outgoing::text(reason, None, destination(chat), None);
            // A refused adapter call left a failed row and a log line, and the press stays
            // refused. A refusal that was not recorded fails the press.
            self.store
                .sender
                .deliver(selected.clone(), outgoing)
                .await
                .map_err(|_| "the menu refusal was not sent")?;
        }
        Ok(false)
    }
}
