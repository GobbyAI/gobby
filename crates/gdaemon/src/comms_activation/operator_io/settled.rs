//! Presses settled but not yet committed, each kept with what it settled under. A menu press
//! commits through its selection and never selects by id again; a question press answers under
//! its lease.
//!
//! An entry lives exactly as long as its own inbound row is in flight: its commit takes it,
//! and the inbound batch releases every row it settled when it ends, however it ends. The
//! table is bounded by the rows in flight, never by evicting a press already admitted.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use gobby_comms::telegram_questions::QUESTION_ACTION;

use super::{
    ActiveChannel, ChannelConfig, CommsMessage, FenceCapture, NativeOperator, Uuid, value_uuid,
};

/// The selection a press settled under, and the lease.
type Admitted = (ActiveChannel, FenceCapture);

#[derive(Default)]
pub(super) struct Settled(Mutex<HashMap<Uuid, Admitted>>);

impl Settled {
    /// Keeps both for the press `row` until its commit or its batch's end.
    pub(super) fn keep(&self, row: Uuid, selected: ActiveChannel, lease: FenceCapture) {
        self.lock().insert(row, (selected, lease));
    }

    /// Takes what the press `row` settled under, if its batch still holds it.
    pub(super) fn take(&self, row: Uuid) -> Option<Admitted> {
        self.lock().remove(&row)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Admitted>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(in crate::comms_activation) fn is_question_press(row: &CommsMessage) -> bool {
    row.content_type == "callback" && row.metadata_json["callback_action"] == QUESTION_ACTION
}

impl NativeOperator {
    /// The lease this task runs under, or the one current now.
    pub(in crate::comms_activation) fn lease(&self) -> FenceCapture {
        let pool = &self.store.pool;
        FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence())
    }

    /// Admits a press on a question's button and keeps its lease. Who may press was decided by
    /// the callback's admission; whether the question is still open, by its controller.
    pub(in crate::comms_activation) fn settle_question(
        &self,
        channel: &ChannelConfig,
        row: &CommsMessage,
    ) -> bool {
        let metadata = &row.metadata_json;
        if channel.channel_type != "telegram"
            || !is_question_press(row)
            || metadata["callback_status"] != "ok"
            || value_uuid(&metadata["callback_source_id"]).is_none()
        {
            return false;
        }
        let selected = self.store.select(channel.id);
        let Some(selected) = selected.filter(|entry| entry.config.name == channel.name) else {
            return false;
        };
        self.settled.keep(row.id, selected, self.lease());
        true
    }

    /// The lease the question press `row` settled under.
    pub(in crate::comms_activation) fn question_lease(&self, row: Uuid) -> Option<FenceCapture> {
        self.settled.take(row).map(|(_, lease)| lease)
    }
}
