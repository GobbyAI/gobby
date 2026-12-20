use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceRebind, WorkspaceUnavailable,
};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum BindingCall {
    BindUnchanged(DefinitionBindingRequest),
    Rebind(DefinitionBindingRequest),
    Rollback {
        receipt: String,
        step_lock_free: Option<bool>,
    },
}

pub struct FixtureDefinitionWorkspaceBinding {
    replies: Mutex<VecDeque<Result<WorkspaceRebind<String>, WorkspaceUnavailable>>>,
    calls: Mutex<Vec<BindingCall>>,
    pub entered: Notify,
    pub release: Notify,
    pub pause: bool,
    pub rollback_probe: Option<(Arc<Pool>, Uuid)>,
    pub rollback_refusal: Option<WorkspaceUnavailable>,
}

impl FixtureDefinitionWorkspaceBinding {
    pub fn new(
        replies: impl IntoIterator<Item = Result<WorkspaceRebind<String>, WorkspaceUnavailable>>,
    ) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
            entered: Notify::new(),
            release: Notify::new(),
            pause: false,
            rollback_probe: None,
            rollback_refusal: None,
        }
    }

    pub fn take_calls(&self) -> Vec<BindingCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    /// The next scripted reply; an empty script answers unavailable, so an
    /// unexpected binding call reaches the row's own assertions.
    fn next_reply(&self) -> Result<WorkspaceRebind<String>, WorkspaceUnavailable> {
        self.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
            Err(WorkspaceUnavailable {
                reason: "no scripted reply".to_string(),
            })
        })
    }
}

impl DefinitionWorkspaceBinding for FixtureDefinitionWorkspaceBinding {
    type Receipt = String;

    fn bind_unchanged<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<String, WorkspaceUnavailable>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(BindingCall::BindUnchanged(request.clone()));
            self.next_reply().map(|reply| reply.dir)
        })
    }

    fn rebind<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<WorkspaceRebind<Self::Receipt>, WorkspaceUnavailable>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(BindingCall::Rebind(request.clone()));
            if self.pause {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.next_reply()
        })
    }

    fn rollback(&self, receipt: Self::Receipt) -> BoxFut<'_, Result<(), WorkspaceUnavailable>> {
        Box::pin(async move {
            let step_lock_free = if let Some((pool, session_id)) = &self.rollback_probe {
                let key = format!("agent_step_instance:{session_id}");
                Some(
                    pool.transaction(None, async |tx| -> Result<bool, TransactionError> {
                        let row = tx
                            .query_one("SELECT pg_try_advisory_xact_lock(hashtext($1))", &[&key])
                            .await?;
                        Ok(row.get(0))
                    })
                    .await
                    .map_err(|error| WorkspaceUnavailable {
                        reason: format!("rollback probe: {error}"),
                    })?,
                )
            } else {
                None
            };
            self.calls.lock().unwrap().push(BindingCall::Rollback {
                receipt,
                step_lock_free,
            });
            self.rollback_refusal.clone().map_or(Ok(()), Err)
        })
    }
}
