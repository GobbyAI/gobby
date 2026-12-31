//! When a prompt's answer brings the printed code that ties its Codex thread to a pane.
//!
//! Only a thread on a shared Codex host needs one: any other CLI's hooks come from its own
//! window. The line goes out with the prompt's answer and never with a start's, since Codex has
//! no window to draw it in yet. The seat repair has run by then, so a pane it could prove is
//! already bound.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::admission::PeerClaimant;
use gobby_core::postgres_pool::Pool;
use gobby_ingress::adapter_execution::AnswerNotice;
use gobby_ingress::envelope::Envelope;
use gobby_ingress::sessions::credential_settlement::is_session_start_hook;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::SessionRow;
use gobby_terminals::repository::session_binding::live_for_session;
use gobby_workflows::event::SessionSource;
use serde_json::Value;
use uuid::Uuid;

use super::HookExecution;
use super::steps::Translator;
use crate::codex_window_code::{CodeOwner, WindowLimits, WindowLinker};

impl HookExecution {
    /// Notes that a Codex hook arrived, before the delivery writes anything: its thread may be
    /// in a turn now. A start lets the thread get codes again.
    pub(super) async fn note_codex_hook(
        &self,
        rows: &HookRows<'_>,
        hub: Uuid,
        envelope: &Envelope,
    ) {
        let source = SessionSource::Codex.as_str();
        if envelope.source != source {
            return;
        }
        let Some(linker) = self.context.extension::<Arc<WindowLinker>>() else {
            return;
        };
        let Some(thread) = envelope
            .input_data
            .get("session_id")
            .and_then(Value::as_str)
        else {
            return;
        };
        if is_session_start_hook(source, &envelope.hook_type) {
            linker.codes.thread_started(thread);
        }
        // Without a row the thread holds no pane that could be taken.
        match rows
            .find_by_external_id_any_project(thread, source, Some("terminal"), hub)
            .await
        {
            Ok(Some(row)) => linker.codes.hook_arrived(row.id),
            Ok(None) => {}
            // Any holder may be the one in a turn now, so no open code may take a pane.
            Err(_) => {
                linker.codes.void_open();
                tracing::warn!("The session of a Codex hook cannot be read");
            }
        }
    }

    /// The line with a one-time code, for the live prompt of a shared host's thread whose
    /// session holds no live pane. `submitted_at` is the time the composer got for that prompt.
    pub(super) async fn window_notice(
        &self,
        pool: &Pool,
        delivery: &Translator,
        row: Option<&SessionRow>,
        submitted_at: DateTime<Utc>,
    ) -> Option<AnswerNotice> {
        let envelope = &delivery.envelope;
        if envelope.source != SessionSource::Codex.as_str()
            || envelope.hook_type != "UserPromptSubmit"
            // A subagent's answer is drawn in no window of its own.
            || envelope.input_data.get("agent_id").is_some_and(|id| !id.is_null())
        {
            return None;
        }
        let Some(PeerClaimant::SharedHost { parent_pid, .. }) =
            delivery.caller.peer.as_ref()?.claimant()
        else {
            return None;
        };
        let row = row?;
        let linker = self.context.extension::<Arc<WindowLinker>>()?;
        let values = &self.context.config_epoch().active_values;
        // Without a terminal host no pane could show the code.
        if values.get("terminal_host.enabled") == Some(&Value::Bool(false)) {
            return None;
        }
        let limits = WindowLimits::read(values)
            .inspect_err(|key| tracing::warn!(key, "A limit of the printed code is out of range"))
            .ok()?;
        let pane = pool
            .transaction(None, async |tx| live_for_session(tx, row.id).await)
            .await
            // The error can hold the hub's address.
            .inspect_err(|_| tracing::warn!("The pane of a session cannot be read"))
            .ok()?;
        if pane.is_some() {
            return None;
        }
        let owner = CodeOwner {
            thread: row.external_id.clone(),
            session: row.id,
            host_pid: *parent_pid,
            submitted_at,
        };
        linker.notice(owner, limits)
    }
}
