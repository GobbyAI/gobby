use std::ops::Deref;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::{
    compact_continuation::{
        CompactSeat, SameTerminal, arm_native_compact_wait, resolve_compact_seat,
    },
    hook_rows::{HookContextUsage, HookRows},
    model::SessionRow,
};
use time::OffsetDateTime;

use super::provider_recovery::WakeBinding;
use crate::hook_handlers::{
    compaction::{CompactionEffect, CompactionSession, CompactionSessions, CompactionTarget},
    session_start::{
        admission::native::start_row,
        response::context_variables::{
            clear_queued_context, prepare_context_loss, reset_agent_context,
            stamp_compact_notification,
        },
    },
};

pub trait CompactTaskContext: Sync {
    fn current_context<'a>(&'a self, row: &'a SessionRow) -> CompactionEffect<'a, Option<String>>;
}

/// `rows` is borrowed from the delivery, or boxed by an owner that keeps these sessions.
pub struct NativeCompactionSessions<'a, R> {
    pub pool: &'a Pool,
    pub rows: R,
    pub binding: WakeBinding<'a>,
    pub tasks: &'a dyn CompactTaskContext,
}

impl<'r, R: Deref<Target = HookRows<'r>>> NativeCompactionSessions<'r, R> {
    async fn get(&self, target: CompactionTarget) -> Result<Option<SessionRow>, HandlerError> {
        let binding = self.binding;
        if target.id != binding.session
            || target.scope.machine_id != binding.scope.machine_id
            || target.scope.project_id != binding.scope.project_id
        {
            return Ok(None);
        }
        Ok(self
            .rows
            .get(target.id)
            .await
            .map_err(|_| unavailable())?
            .filter(|row| {
                row.machine_id == binding.scope.machine_id
                    && row.project_id == binding.scope.project_id
                    && row.source == binding.source
                    && row.external_id == binding.external_id
            }))
    }
}

impl<'r, R: Deref<Target = HookRows<'r>> + Sync> CompactionSessions
    for NativeCompactionSessions<'r, R>
{
    fn load(&self, target: CompactionTarget) -> CompactionEffect<'_, Option<CompactionSession>> {
        Box::pin(async move {
            Ok(self.get(target).await?.map(|row| CompactionSession {
                id: row.id,
                machine_id: Some(row.machine_id),
                project_id: Some(row.project_id),
                source: row.source,
                external_id: row.external_id,
                model: row.model,
                context_window: row.context_window,
                terminal_context: row.terminal_context,
            }))
        })
    }

    fn set_awaiting_handoff(&self, target: CompactionTarget) -> CompactionEffect<'_, bool> {
        self.set_awaiting_handoff_with_proof(target, None)
    }

    fn set_awaiting_handoff_with_proof<'a>(
        &'a self,
        target: CompactionTarget,
        proof: Option<&'a dyn SameTerminal>,
    ) -> CompactionEffect<'a, bool> {
        Box::pin(async move {
            let Some(row) = self.get(target).await? else {
                return Ok(false);
            };
            let session = match resolve_compact_seat(
                self.pool,
                target.scope,
                row.id,
                (&row.source, &row.external_id),
                proof,
            )
            .await
            .map_err(|_| unavailable())?
            {
                CompactSeat::Bound => row.id,
                CompactSeat::VerifiedOwner { session, .. } => session,
                CompactSeat::Refused => return Ok(false),
            };
            let armed = arm_native_compact_wait(self.pool, row.id, session)
                .await
                .map_err(|_| unavailable())?;
            if session != row.id && !armed {
                return Ok(false);
            }
            self.rows
                .update_session_status(session, "awaiting_handoff", false)
                .await
                .map_err(|_| unavailable())
        })
    }

    fn reset_context_usage<'a>(
        &'a self,
        target: CompactionTarget,
        usage: HookContextUsage<'a>,
    ) -> CompactionEffect<'a, bool> {
        Box::pin(async move {
            if self.get(target).await?.is_none() {
                return Ok(false);
            }
            self.rows
                .update_context_usage(target.id, usage)
                .await
                .map_err(|_| unavailable())
        })
    }

    fn prepare_context_loss(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async move {
            if let Some(row) = self.get(target).await?.and_then(start_row) {
                prepare_context_loss(self.pool, &row).await?;
            }
            Ok(())
        })
    }

    fn stamp_compact_notification(
        &self,
        target: CompactionTarget,
        at: DateTime<Utc>,
    ) -> CompactionEffect<'_> {
        Box::pin(async move {
            let at = OffsetDateTime::from_unix_timestamp_nanos(
                i128::from(at.timestamp_micros()) * 1_000,
            )
            .map_err(|_| unavailable())?;
            if let Some(row) = self.get(target).await?.and_then(start_row) {
                stamp_compact_notification(self.pool, &row, at).await?;
            }
            Ok(())
        })
    }

    fn reset_agent_context(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async move {
            if let Some(row) = self.get(target).await?.and_then(start_row) {
                reset_agent_context(self.pool, &row).await?;
            }
            Ok(())
        })
    }

    fn clear_queued_context(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async move {
            if let Some(row) = self.get(target).await?.and_then(start_row) {
                clear_queued_context(self.pool, &row).await?;
            }
            Ok(())
        })
    }

    fn restore_task_context(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async move {
            if let Some(row) = self.get(target).await?
                && let Some(text) = self.tasks.current_context(&row).await?
                && let Some(row) = start_row(row)
            {
                crate::hook_handlers::session_start::response::context_variables::persist_task_context(self.pool, &row, &text).await?;
            }
            Ok(())
        })
    }
}

fn unavailable() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "Scoped compaction session state is unavailable".into(),
    }
}
