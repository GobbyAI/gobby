use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::composer::{ComposerRelease, ComposerReleasePort};
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_terminals::repository::{self, Terminal};
use gobby_terminals::write_api::Route;
use serde_json::json;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::state::TerminalRouteSlot;
use super::terminal_for_session;

pub(crate) struct NativeTargetGate {
    pool: Arc<Pool>,
    routes: TerminalRouteSlot,
    ledger: Arc<Mutex<ComposerLedger>>,
    #[cfg(test)]
    pub(crate) writer_waiting: tokio::sync::Notify,
}

impl NativeTargetGate {
    pub(crate) fn new(
        pool: Arc<Pool>,
        routes: TerminalRouteSlot,
        ledger: Arc<Mutex<ComposerLedger>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            routes,
            ledger,
            #[cfg(test)]
            writer_waiting: tokio::sync::Notify::new(),
        })
    }

    pub(crate) fn release_port(self: &Arc<Self>) -> ComposerReleasePort {
        ComposerReleasePort(self.clone())
    }

    fn route(&self) -> Option<Arc<Route>> {
        self.routes.read().ok()?.clone()
    }
}

pub(super) fn same_binding(before: &Terminal, after: &Terminal) -> bool {
    before.id == after.id
        && before.session_id == after.session_id
        && before.project_id == after.project_id
        && before.machine_id == after.machine_id
        && before.host_epoch == after.host_epoch
        && before.backend == after.backend
        && before.attempt_generation == after.attempt_generation
}

impl ComposerRelease for NativeTargetGate {
    fn release<'a>(
        &'a self,
        session_id: &'a str,
        _caller_session_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, DomainError>> {
        Box::pin(async move {
            let unavailable = || {
                DomainError::new(DomainErrorClass::Unavailable, "Terminal manager not available")
            };
            let bound = terminal_for_session(&self.pool, session_id, None, "", None, false)
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(|| {
                    DomainError::new(
                        DomainErrorClass::Missing,
                        format!("Session {session_id} has no live terminal"),
                    )
                    .with_detail(json!({"error_code": "no_live_terminal"}))
                })?;
            let session = Uuid::parse_str(session_id).map_err(|_| unavailable())?;
            let route = self.route().ok_or_else(unavailable)?;
            let lock = route.coordinator().lock_verified_submit(bound.id);
            #[cfg(test)]
            let lock = {
                let mut lock = Box::pin(lock);
                std::future::poll_fn(move |cx| {
                    let result = std::future::Future::poll(lock.as_mut(), cx);
                    if result.is_pending() {
                        self.writer_waiting.notify_one();
                    }
                    result
                })
            };
            let _hold = lock.await;
            let mut ledger = self.ledger.lock().await;
            let released = self.pool.transaction(None, async |tx| {
                // Keep replacement of this pane from racing the ledger update.
                let locked = tx.query_opt(
                    "SELECT id::text FROM terminals WHERE id = $1::text::uuid FOR UPDATE",
                    &[&bound.id.to_string()],
                ).await?;
                if locked.is_none()
                    || repository::session_binding::live_for_session(tx, session).await? != Some(bound.id)
                    || !repository::get(tx, bound.id).await?.is_some_and(|row| same_binding(&bound, &row))
                {
                    return Ok::<_, repository::RepositoryError>(false);
                }
                let routes = self.routes.read().ok();
                if !routes.as_ref().and_then(|slot| slot.as_ref()).is_some_and(|live| Arc::ptr_eq(live, &route)) {
                    return Ok(false);
                }
                ledger.release(&bound.id.to_string());
                Ok(true)
            }).await.map_err(|_| unavailable())?;
            if released {
                Ok(bound.id.to_string())
            } else {
                Err(unavailable())
            }
        })
    }
}
