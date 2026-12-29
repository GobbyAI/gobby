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
use gobby_comms::inbound_access::allowed_senders;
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

use super::store::{ADMITTED, MachineSessions};
use super::{NativeOperator, Outgoing, source_matches, value_uuid};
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

/// Whether `row` came from a sender the channel names, in their own private chat or one of its
/// topics. `*` names nobody.
fn from_named_sender(channel: &ChannelConfig, row: &CommsMessage) -> bool {
    let metadata = &row.metadata_json;
    metadata["conversation_type"] == "private"
        && metadata["external_user_id"].as_str().is_some_and(|sender| {
            metadata["chat_id"].as_str() == Some(sender)
                && allowed_senders(&channel.config_json).contains(sender)
        })
}

/// The chat, and the topic in it, that a command or press came from and is answered in.
struct Place {
    chat: String,
    thread: Option<String>,
}

impl Place {
    fn of(row: &CommsMessage) -> Option<Self> {
        Some(Self {
            chat: row.metadata_json["chat_id"].as_str()?.to_owned(),
            thread: row.platform_thread_id.clone(),
        })
    }

    fn conversation(&self) -> String {
        match &self.thread {
            Some(thread) => format!("topic:{}:{thread}", self.chat),
            None => format!("dm:{}", self.chat),
        }
    }

    fn destination(&self) -> Map<String, Value> {
        let mut metadata = Map::from_iter([("platform_destination".into(), json!(self.chat))]);
        if let Some(thread) = &self.thread {
            metadata.insert("thread_id".into(), json!(thread));
        }
        metadata
    }
}

/// A menu always fits one message, so an edit adds no chunk to record.
struct OneChunk;

impl ChunkRecorder for OneChunk {
    fn record(&self, _: Vec<String>) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }
}

impl NativeOperator {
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
        let Some(place) = Place::of(row) else {
            return;
        };
        let answer = async {
            if !from_named_sender(channel, row) {
                return self
                    .send(&selected, NOT_AUTHORIZED, place.destination())
                    .await;
            }
            let menu = self.menu(channel.id, &place, 0).await?;
            self.send_menu(&selected, &place, &menu).await
        };
        let answer = async {
            if answer.await.is_err() {
                self.undelivered(&selected, &place).await;
            }
        };
        self.lease().scope(answer).await;
    }

    /// Settles a press on a menu, or with `commit` answers the stored press: carries it out or
    /// refuses it.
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
        let kept = lease.clone();
        let press = async {
            let answered = self.press(channel, row, selected.clone(), kept, commit);
            match answered.await {
                // A stored press is consumed even when its answer failed (`_consume_safely`).
                Err(_) if commit => {
                    tracing::warn!(message_id = %row.id, "communications inbound action failed");
                    if let Some(place) = Place::of(row) {
                        self.undelivered(&selected, &place).await;
                    }
                    Ok(true)
                }
                answered => answered,
            }
        };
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
        let metadata = &row.metadata_json;
        // Only a press that was accepted, in a private chat, is kept at all.
        if metadata["callback_status"] != "ok" || metadata["conversation_type"] != "private" {
            return Ok(false);
        }
        let Some(place) = Place::of(row) else {
            return Ok(false);
        };
        if !commit {
            // The press is stored first, and answered or refused after that.
            self.settled.keep(row.id, selected, lease);
            return Ok(true);
        }
        if !from_named_sender(channel, row) {
            return self.menu_refusal(&selected, &place, NOT_AUTHORIZED).await;
        }
        let Some(source) = value_uuid(&metadata["callback_source_id"]) else {
            return Ok(false);
        };
        let source = store::get_message(&self.store.pool, source).await?;
        let Some(source) = source.filter(|source| {
            let known_id = metadata["callback_source_message_id"]
                .as_str()
                .unwrap_or_default();
            source_matches(source, channel.id, &place.chat, known_id)
                && source.metadata_json["callback_action"] == AGENT_TARGET
                && value_uuid(&source.metadata_json["agent_channel_id"]) == Some(channel.id)
        }) else {
            return self
                .menu_refusal(&selected, &place, "This agent menu is invalid.")
                .await;
        };
        let Some(press) = Press::parse(&row.content, channel.id) else {
            return self
                .menu_refusal(&selected, &place, "This agent choice is invalid.")
                .await;
        };
        if let Press::Choose { target, .. } = press {
            let sessions = MachineSessions(&self.store);
            let running = match sessions.session(target).await? {
                Some(session) => sessions.eligible(&session, false).await?,
                None => false,
            };
            if !running {
                return self.menu_refusal(&selected, &place, NOT_RUNNING).await;
            }
        }
        if !self.current(&selected) {
            return Ok(false);
        }
        let (target, page) = match press {
            Press::Page(page) => {
                let turned = self.refresh(&selected, &source, &place, page).await;
                if turned.is_err() {
                    self.undelivered(&selected, &place).await;
                }
                return Ok(true);
            }
            Press::Choose { target, page } => (target, page),
        };
        let conversation = place.conversation();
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
            return self.menu_refusal(&selected, &place, reason).await;
        }
        self.confirm(&selected, &source, &place, target, page).await;
        Ok(true)
    }

    /// Shows the saved choice on the pressed menu, or on a new one, and says which seat has it.
    async fn confirm(
        &self,
        selected: &ActiveChannel,
        source: &CommsMessage,
        place: &Place,
        target: Uuid,
        page: i64,
    ) {
        let refreshed = self.refresh(selected, source, place, page).await;
        let note = if refreshed.is_ok() {
            ""
        } else {
            let replaced = async {
                let menu = self.menu(selected.config.id, place, page).await?;
                self.send_menu(selected, place, &menu).await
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
            .send(selected, &answer, place.destination())
            .await
            .is_err()
        {
            tracing::warn!(
                error_kind = "send",
                "an agent choice was saved but not confirmed"
            );
        }
    }

    /// The menu of every project's eligible live seats for the conversation at `place`.
    async fn menu(&self, channel: Uuid, place: &Place, page: i64) -> Result<Menu, SinkError> {
        let sessions = MachineSessions(&self.store);
        let mut eligible = Vec::new();
        for session in sessions.live_sessions(SEAT_LIMIT).await? {
            if sessions.eligible(&session, false).await? {
                eligible.push(session.id);
            }
        }
        let seats = sender_label::seats(&self.store.pool, &eligible).await?;
        let current = self
            .attached_session(channel, &place.conversation())
            .await?;
        Ok(Menu::new(seats, current, channel, page))
    }

    async fn send_menu(
        &self,
        selected: &ActiveChannel,
        place: &Place,
        menu: &Menu,
    ) -> Result<(), SinkError> {
        let mut metadata = place.destination();
        metadata.insert("callback_action".into(), json!(AGENT_TARGET));
        metadata.insert("agent_channel_id".into(), json!(selected.config.id));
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
        place: &Place,
        page: i64,
    ) -> Result<(), SinkError> {
        let menu = self.menu(selected.config.id, place, page).await?;
        let edit = StoredEdit {
            source,
            content: &menu.text,
            chat_id: &place.chat,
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
    async fn undelivered(&self, selected: &ActiveChannel, place: &Place) {
        tracing::warn!(error_kind = "menu", "an agent menu action was not answered");
        let text = "The action could not be delivered.";
        let _ = self.send(selected, text, place.destination()).await;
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
        place: &Place,
        reason: &str,
    ) -> Result<bool, SinkError> {
        if self.current(selected) {
            let outgoing = Outgoing::text(reason, None, place.destination(), None);
            // A refused adapter call left a failed row and a log line, and the press stays
            // refused. A refusal that was not recorded is an error, which `agent_menu` answers.
            self.store
                .sender
                .deliver(selected.clone(), outgoing)
                .await
                .map_err(|_| "the menu refusal was not sent")?;
        }
        Ok(false)
    }
}
