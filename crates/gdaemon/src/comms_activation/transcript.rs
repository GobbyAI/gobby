use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use gobby_comms::adapter::{OutboundMessage, TranscriptSendError};
use gobby_comms::attachments::{
    AttachmentStart, ConversationBindings, TranscriptBinding, TranscriptBindingGuard,
    stored_target_names,
};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::outbound::{rate_limits, transcript as ledger};
use gobby_comms::rate_limiter::TokenBucketRateLimiter;
use gobby_comms::retention::RETENTION_DAYS;
use gobby_comms::runtime::ChannelRuntime;
use gobby_comms::store;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_sessions::transcript_mirror::{Effect, MirrorError, MirrorStart, TranscriptMirror};
use serde_json::{Map, Value, json};
use tokio::{sync::watch, time::Instant};
use uuid::Uuid;

use super::ConfigEpoch;
use super::outbound::{BrowserEvents, Interrupted, OutboundEvents, Sends};
use super::telegram::sender_label;

#[derive(Default)]
struct RowPermits(Mutex<HashSet<Uuid>>);

impl RowPermits {
    fn lock(&self) -> MutexGuard<'_, HashSet<Uuid>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn try_take(&self, id: Uuid) -> Option<RowPermit<'_>> {
        if !self.lock().insert(id) {
            return None;
        }
        Some(RowPermit { permits: self, id })
    }
}

struct RowPermit<'a> {
    permits: &'a RowPermits,
    id: Uuid,
}

impl Drop for RowPermit<'_> {
    fn drop(&mut self) {
        self.permits.lock().remove(&self.id);
    }
}

pub(super) struct NativeTranscriptMirror {
    pool: Arc<Pool>,
    machine_id: Uuid,
    runtime: Arc<ChannelRuntime>,
    bindings: Arc<ConversationBindings>,
    limiter: Arc<TokenBucketRateLimiter>,
    config: watch::Receiver<ConfigEpoch>,
    events: Arc<BrowserEvents>,
    /// The sender's calls: the end of a lease waits for a part in progress, and sends no other.
    sends: Sends,
    permits: RowPermits,
}

impl NativeTranscriptMirror {
    pub(super) fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        runtime: Arc<ChannelRuntime>,
        bindings: Arc<ConversationBindings>,
        (limiter, sends): (Arc<TokenBucketRateLimiter>, Sends),
        config: watch::Receiver<ConfigEpoch>,
        events: Arc<BrowserEvents>,
    ) -> Self {
        Self {
            pool,
            machine_id,
            runtime,
            bindings,
            limiter,
            config,
            events,
            sends,
            permits: RowPermits::default(),
        }
    }

    fn fence(&self) -> FenceCapture {
        FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence())
    }

    async fn submit(
        &self,
        session: Uuid,
        key: &str,
        content: &str,
        metadata: Option<&Map<String, Value>>,
        hold: bool,
    ) -> Result<(), MirrorError> {
        let id = ledger::delivery_id(session, key);
        let permit = self.permits.try_take(id).ok_or_else(unavailable)?;
        let gate = self.bindings.transcript_gate().await;
        let existing = store::get_message(&self.pool, id).await.map_err(storage)?;
        if let Some(row) = &existing {
            if row.session_id != Some(session) || row.metadata_json["transcript_message_id"] != key
            {
                // Holding is the last way to hand a block over, so its answer is final.
                return Err(if hold {
                    MirrorError::Refused
                } else {
                    unavailable()
                });
            }
            if hold {
                return Ok(());
            }
            if row.content != content {
                return Err(failed("transcript content changed"));
            }
            if row.status == "sent" {
                return Ok(());
            }
        }
        let Some(binding) = self.resolve_binding(&gate, session).await? else {
            // Without any chat the reply is done. For one that is not restored yet it waits, and
            // the later replies wait behind it.
            return if self.pending_channels(session).await?.is_empty() {
                Ok(())
            } else {
                Err(MirrorError::SeamUnavailable)
            };
        };
        let row = match existing {
            Some(row) => row,
            None => {
                self.new_reply(id, session, key, content, metadata, &binding)
                    .await?
            }
        };
        self.retire_other_routes(session, &binding).await?;
        if !matches_route(&row, &binding) {
            return Err(unavailable());
        }
        gate.if_current(&binding, || ()).ok_or_else(unavailable)?;
        if hold {
            ledger::hold(&self.pool, &row).await.map_err(storage)?;
            return Ok(());
        }
        let reservation = ledger::reserve(&self.pool, &row).await.map_err(storage)?;
        drop(gate);
        drop(permit);
        self.deliver_reserved(session, binding, reservation).await
    }

    async fn new_reply(
        &self,
        id: Uuid,
        session: Uuid,
        key: &str,
        content: &str,
        incoming: Option<&Map<String, Value>>,
        binding: &TranscriptBinding,
    ) -> Result<CommsMessage, MirrorError> {
        let mut metadata = block_metadata(key, incoming)?;
        let label =
            sender_label::resolve(&self.pool, self.machine_id, &binding.channel, Some(session))
                .await
                .map_err(storage)?;
        metadata["transcript_message_id"] = json!(key);
        metadata["platform_destination"] = json!(binding.destination);
        metadata["telegram_sender_label"] = json!(label);
        Ok(CommsMessage {
            id,
            channel_id: binding.channel.id,
            direction: Direction::Outbound,
            content: content.to_owned(),
            created_at: Utc::now(),
            identity_id: None,
            content_type: "text".to_owned(),
            platform_message_id: None,
            platform_thread_id: binding.thread.clone(),
            session_id: Some(session),
            status: "pending".to_owned(),
            error: None,
            metadata_json: metadata,
        })
    }

    async fn retry(&self, session: Uuid) -> Result<(), MirrorError> {
        {
            let gate = self.bindings.transcript_gate().await;
            let Some(binding) = self.resolve_binding(&gate, session).await? else {
                return Ok(());
            };
            self.retire_other_routes(session, &binding).await?;
            let protected: Vec<_> = self.permits.lock().iter().copied().collect();
            ledger::expire_waiting_except(&self.pool, session, &protected)
                .await
                .map_err(storage)?;
        }
        for row in ledger::retryable(&self.pool, session)
            .await
            .map_err(storage)?
        {
            let Some(key) = row.metadata_json["transcript_message_id"].as_str() else {
                continue;
            };
            // A refused row must not starve independent ready rows.
            let _ = self.submit(session, key, &row.content, None, false).await;
        }
        Ok(())
    }

    async fn resolve_binding(
        &self,
        gate: &TranscriptBindingGuard<'_>,
        session: Uuid,
    ) -> Result<Option<TranscriptBinding>, MirrorError> {
        gate.resolve(session).await.map_err(storage)
    }

    /// The enabled channels whose stored target names the session while no chat of it is in
    /// memory: its target is not restored yet.
    async fn pending_channels(&self, session: Uuid) -> Result<Vec<ChannelConfig>, MirrorError> {
        let mut holders = self.bindings.raw_bindings().into_iter();
        if holders.any(|holder| holder.session_id == session) {
            return Ok(Vec::new());
        }
        let mut channels = store::list_channels(&self.pool, true)
            .await
            .map_err(storage)?;
        channels.retain(|channel| stored_target_names(channel, session));
        Ok(channels)
    }

    /// The start of a chat that is not restored yet, from its stored target, so that a channel
    /// that never comes up holds up no transcript pass. The first look spares every other
    /// session the gate; only what is read under the gate counts.
    async fn stored_start(&self, session: Uuid) -> Result<Option<AttachmentStart>, MirrorError> {
        if self.pending_channels(session).await?.is_empty() {
            return Ok(None);
        }
        let gate = self.bindings.transcript_gate().await;
        if let Some(start) = self.bindings.attachment_start(session) {
            return Ok(Some(start));
        }
        let channels = self.pending_channels(session).await?;
        gate.stored_start(&channels, session).await.map_err(storage)
    }

    async fn retire_other_routes(
        &self,
        session: Uuid,
        binding: &TranscriptBinding,
    ) -> Result<(), MirrorError> {
        ledger::cancel_other_routes(
            &self.pool,
            session,
            binding.channel.id,
            &binding.destination,
            binding.thread.as_deref(),
        )
        .await
        .map_err(storage)
    }

    async fn deliver_reserved(
        &self,
        session: Uuid,
        binding: TranscriptBinding,
        reservation: ledger::Reservation,
    ) -> Result<(), MirrorError> {
        match reservation {
            ledger::Reservation::Acquired(row, claim) => {
                self.deliver(session, &binding, &row, claim).await
            }
            ledger::Reservation::Existing(row) if row.status == "sent" => Ok(()),
            ledger::Reservation::ContentChanged => Err(failed("transcript content changed")),
            _ => Err(unavailable()),
        }
    }

    async fn deliver(
        &self,
        session: Uuid,
        binding: &TranscriptBinding,
        row: &CommsMessage,
        claim: Uuid,
    ) -> Result<(), MirrorError> {
        let channel_id = row.channel_id;
        let Some((active, generation)) = self
            .runtime
            .admitting_channel(&binding.channel.name)
            .filter(|(active, _)| binding.channel.enabled && active.config.id == channel_id)
        else {
            return self.defer(row, claim).await;
        };
        let message = render_message(row).ok_or_else(unavailable)?;
        let rendered = match active
            .adapter
            .render_transcript(&message, row.metadata_json.get(ledger::LINK_PREVIEWS))
        {
            Ok(rendered) => rendered,
            Err(TranscriptSendError::Unavailable) => return self.defer(row, claim).await,
            Err(_) => {
                let _permit = self.permits.try_take(row.id).ok_or_else(unavailable)?;
                return self.end(row, claim, ledger::AttemptEnd::Incompatible).await;
            }
        };
        let (rate, burst) = rate_limits(&self.config.borrow(), &active.config);
        let _ = self.limiter.configure_channel(channel_id, rate, burst);
        loop {
            // Counted until the part is confirmed. What the end of the lease leaves, the ledger
            // keeps for the next one; after a lost lease the claim is not this daemon's to end.
            let live = match self.sends.accept(Uuid::new_v4()) {
                Ok(live) => live,
                Err(Interrupted::Lost) => return Err(unavailable()),
                Err(Interrupted::Ending) => return self.defer(row, claim).await,
            };
            match live.run(self.limiter.wait_if_needed(channel_id)).await {
                Ok(Ok(_)) => {}
                Err(Interrupted::Lost) => return Err(unavailable()),
                Ok(Err(_)) | Err(Interrupted::Ending) => return self.defer(row, claim).await,
            }
            let _permit = self.permits.try_take(row.id).ok_or_else(unavailable)?;
            let gate = self.bindings.transcript_gate().await;
            let Some(current) = self.resolve_binding(&gate, session).await? else {
                return self.defer_claim(row, claim).await;
            };
            if !binding.same_installation(&current) || !matches_route(row, &current) {
                self.retire_other_routes(session, &current).await?;
                return self.end(row, claim, ledger::AttemptEnd::Retired).await;
            }
            if !current.channel.enabled || current.channel.name != active.config.name {
                return self.defer_claim(row, claim).await;
            }
            let lease_limit = Instant::now() + ledger::LEASE_DURATION;
            let manifest = ledger::RenderManifest {
                digest: rendered.digest,
                part_count: rendered.parts.len(),
            };
            let index = match ledger::renew_for_channel(
                &self.pool,
                row,
                claim,
                manifest,
                &active.config,
                &rendered.link_preview_options,
            )
            .await
            .map_err(storage)?
            {
                ledger::PartProgress::Ready { confirmed } => confirmed,
                ledger::PartProgress::Unavailable => return self.defer_claim(row, claim).await,
                ledger::PartProgress::Incompatible => {
                    self.publish_outcome(row.id).await;
                    return Err(failed("transcript render changed"));
                }
            };
            let Some(admission) = gate.if_current(binding, || {
                self.fence().with_current_binding(&self.pool, || {
                    if Instant::now() >= lease_limit {
                        return Err(unavailable());
                    }
                    Ok(generation.admit())
                })
            }) else {
                return self.end(row, claim, ledger::AttemptEnd::Retired).await;
            };
            let Some(admission) = admission.map_err(storage)?? else {
                return self.defer_claim(row, claim).await;
            };
            drop(gate);
            let Some(part) = rendered.parts.get(index) else {
                return self.finish(row, claim).await;
            };
            let result = live.run(active.adapter.send_transcript_part(part)).await;
            drop(admission);
            // A cut part may have arrived: its claim runs out, as after a crash.
            let result = result.map_err(|_| unavailable())?;
            let part_id = match result {
                Ok(id) => id,
                Err(TranscriptSendError::Unavailable) => return self.defer_claim(row, claim).await,
                Err(error) => {
                    let delay = match error {
                        TranscriptSendError::RateLimited(wait) => wait,
                        _ => Duration::ZERO,
                    }
                    .max(self.limiter.backoff_remaining(channel_id));
                    return self
                        .end(row, claim, ledger::AttemptEnd::Failed(delay))
                        .await;
                }
            };
            if !ledger::checkpoint_part(&self.pool, row, claim, index, &part_id)
                .await
                .map_err(storage)?
            {
                return Err(unavailable());
            }
            if index + 1 == rendered.parts.len() {
                return self.finish(row, claim).await;
            }
        }
    }

    async fn defer(&self, row: &CommsMessage, claim: Uuid) -> Result<(), MirrorError> {
        let _permit = self.permits.try_take(row.id).ok_or_else(unavailable)?;
        self.defer_claim(row, claim).await
    }

    async fn defer_claim(&self, row: &CommsMessage, claim: Uuid) -> Result<(), MirrorError> {
        let delay = self.limiter.backoff_remaining(row.channel_id);
        self.end(row, claim, ledger::AttemptEnd::Deferred(delay))
            .await
    }

    async fn end(
        &self,
        row: &CommsMessage,
        claim: Uuid,
        end: ledger::AttemptEnd,
    ) -> Result<(), MirrorError> {
        let failed = matches!(
            end,
            ledger::AttemptEnd::Failed(_) | ledger::AttemptEnd::Incompatible
        );
        let stored = ledger::end_attempt(&self.pool, row, claim, end)
            .await
            .map_err(storage)?;
        if stored && failed {
            self.publish_outcome(row.id).await;
        }
        Err(unavailable())
    }

    async fn finish(&self, row: &CommsMessage, claim: Uuid) -> Result<(), MirrorError> {
        if !ledger::finish_parts(&self.pool, row, claim)
            .await
            .map_err(storage)?
        {
            return Err(unavailable());
        }
        self.publish_outcome(row.id).await;
        Ok(())
    }

    /// Tells the browser how an attempt ended, as stored. The outcome stands if this fails.
    async fn publish_outcome(&self, id: Uuid) {
        let heard = match store::get_message(&self.pool, id).await {
            Ok(Some(message)) => self.events.message_sent(&message).await.is_ok(),
            _ => false,
        };
        if !heard {
            tracing::warn!(message_id = %id, "a transcript reply's event was not delivered");
        }
    }
}

impl TranscriptMirror for NativeTranscriptMirror {
    fn mirror_session_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        metadata: Option<&'a Map<String, Value>>,
    ) -> Effect<'a, ()> {
        Box::pin(self.fence().scope(async move {
            self.submit(
                session_id.parse().map_err(|_| unavailable())?,
                message_id,
                content,
                metadata,
                false,
            )
            .await
        }))
    }

    fn retry_transcript_deliveries<'a>(&'a self, session_id: &'a str) -> Effect<'a, ()> {
        Box::pin(self.fence().scope(async move {
            self.retry(session_id.parse().map_err(|_| unavailable())?)
                .await
        }))
    }

    fn transcript_mirror_start_offset<'a>(
        &'a self,
        session_id: &'a str,
    ) -> Effect<'a, Option<MirrorStart>> {
        Box::pin(self.fence().scope(async move {
            let session = session_id.parse().map_err(|_| unavailable())?;
            let start = match self.bindings.attachment_start(session) {
                Some(start) => Some(start),
                None => self.stored_start(session).await?,
            };
            Ok(start.map(|start| MirrorStart {
                offset: start.offset,
                expired: start.expired,
                kept_for: TimeDelta::days(RETENTION_DAYS),
            }))
        }))
    }

    fn kept_for(&self) -> Option<TimeDelta> {
        Some(TimeDelta::days(RETENTION_DAYS))
    }

    fn hold_transcript_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        content: &'a str,
        metadata: &'a Map<String, Value>,
    ) -> Effect<'a, ()> {
        Box::pin(self.fence().scope(async move {
            self.submit(
                session_id.parse().map_err(|_| unavailable())?,
                message_id,
                content,
                Some(metadata),
                true,
            )
            .await
        }))
    }

    fn get_transcript_delivery<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> Effect<'a, bool> {
        Box::pin(async move {
            let session = session_id.parse().map_err(|_| unavailable())?;
            Ok(
                store::get_message(&self.pool, ledger::delivery_id(session, message_id))
                    .await
                    .map_err(storage)?
                    .is_some_and(|row| {
                        row.session_id == Some(session)
                            && row.metadata_json["transcript_message_id"] == message_id
                    }),
            )
        })
    }
}

fn matches_route(row: &CommsMessage, binding: &TranscriptBinding) -> bool {
    row.channel_id == binding.channel.id
        && row.platform_thread_id == binding.thread
        && row.metadata_json["platform_destination"].as_str() == Some(binding.destination.as_str())
}

fn render_message(row: &CommsMessage) -> Option<OutboundMessage> {
    let mut metadata = Map::new();
    if let Some(label) = row.metadata_json["telegram_sender_label"].as_str() {
        metadata.insert("telegram_sender_label".to_owned(), json!(label));
    }
    Some(OutboundMessage {
        platform_destination: row.metadata_json["platform_destination"]
            .as_str()?
            .to_owned(),
        content: row.content.clone(),
        content_type: row.content_type.clone(),
        platform_thread_id: row.platform_thread_id.clone(),
        id: Some(row.id.to_string()),
        session_id: row.session_id.map(|id| id.to_string()),
        metadata,
    })
}

fn block_metadata(key: &str, incoming: Option<&Map<String, Value>>) -> Result<Value, MirrorError> {
    let Some(incoming) = incoming else {
        return Ok(json!({}));
    };
    let (turn, index) = (
        incoming.get("transcript_turn_id"),
        incoming.get("transcript_block_index"),
    );
    match (turn, index) {
        (None, None) => Ok(json!({})),
        (Some(turn), Some(index)) => {
            let turn = turn
                .as_str()
                .filter(|turn| !turn.is_empty())
                .ok_or_else(unavailable)?;
            let index = index
                .as_u64()
                .and_then(|index| u32::try_from(index).ok())
                .ok_or_else(unavailable)?;
            if key != turn && key != format!("{turn}#{index}") {
                return Err(unavailable());
            }
            Ok(json!({"transcript_turn_id": turn, "transcript_block_index": index}))
        }
        _ => Err(unavailable()),
    }
}

fn unavailable() -> MirrorError {
    failed("transcript delivery unavailable")
}

fn storage(_: impl Sized) -> MirrorError {
    failed("transcript storage unavailable")
}

fn failed(reason: &'static str) -> MirrorError {
    MirrorError::Failed(reason.to_owned())
}
