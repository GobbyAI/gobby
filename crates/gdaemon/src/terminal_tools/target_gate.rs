use std::sync::{Arc, OnceLock};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::composer::{ComposerRelease, ComposerReleasePort, VerifiedComposerCaller};
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::repository::{self, Terminal};
use gobby_terminals::write_api::Route;
use serde_json::json;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::terminal_for_session;
use crate::state::TerminalRouteSlot;

pub(crate) struct NativeTargetGate {
    pool: Arc<Pool>,
    routes: TerminalRouteSlot,
    ledger: OnceLock<Arc<Mutex<ComposerLedger>>>,
    #[cfg(test)]
    pub(crate) writer_waiting: tokio::sync::Notify,
}

impl NativeTargetGate {
    pub(crate) fn new(pool: Arc<Pool>, routes: TerminalRouteSlot) -> Arc<Self> {
        Arc::new(Self {
            pool,
            routes,
            ledger: OnceLock::new(),
            #[cfg(test)]
            writer_waiting: tokio::sync::Notify::new(),
        })
    }

    pub(crate) fn attach_ledger(&self, ledger: Arc<Mutex<ComposerLedger>>) -> bool {
        self.ledger.set(ledger).is_ok()
    }

    #[cfg(test)]
    pub(crate) fn shares_ledger(&self, ledger: &Arc<Mutex<ComposerLedger>>) -> bool {
        self.ledger
            .get()
            .is_some_and(|shared| Arc::ptr_eq(shared, ledger))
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
        && before.attempt_started_at == after.attempt_started_at
        && before.state == after.state
        && before.locator == after.locator
        && before.process == after.process
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Terminal manager not available",
    )
}

fn forbidden() -> DomainError {
    DomainError::new(
        DomainErrorClass::Forbidden,
        "Composer release requires a verified session in the target project",
    )
    .with_detail(json!({"error_code": "forbidden"}))
}

impl ComposerRelease for NativeTargetGate {
    fn release<'a>(
        &'a self,
        _session_id: &'a str,
        _caller_session_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, DomainError>> {
        Box::pin(async { Err(forbidden()) })
    }

    fn release_verified<'a>(
        &'a self,
        session_id: &'a str,
        caller_session_id: Option<&'a str>,
        verified: Option<VerifiedComposerCaller>,
    ) -> BoxFut<'a, Result<String, DomainError>> {
        Box::pin(async move {
            let caller = verified.ok_or_else(forbidden)?;
            let target = Uuid::parse_str(session_id).map_err(|_| forbidden())?;
            if caller_session_id.and_then(|id| Uuid::parse_str(id).ok()) != Some(caller.session)
                || caller.session == target
            {
                return Err(forbidden());
            }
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
            if bound.project_id != caller.project {
                return Err(forbidden());
            }
            if bound.state != repository::State::Live
                || bound.host_epoch.as_deref().is_none_or(str::is_empty)
            {
                return Err(unavailable());
            }
            let route = self.route().ok_or_else(unavailable)?;
            let shared = self.ledger.get().ok_or_else(unavailable)?;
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
            let mut ledger = shared.lock().await;
            let terminal_id = bound.id.to_string();
            self.pool
                .transaction(None, async |tx| {
                    // Lock sessions in a consistent order before the terminal. The release
                    // is local and has no durable SQL mutation to replay on a failed commit.
                    let sessions = tx
                        .query(
                            "SELECT id FROM sessions WHERE id IN ($1, $2) AND project_id = $3
                     AND (id <> $2 OR machine_id = $4)
                     AND status NOT IN ('expired', 'deleted', 'completed', 'cancelled', 'closed')
                     ORDER BY id FOR UPDATE",
                            &[&caller.session, &target, &caller.project, &bound.machine_id],
                        )
                        .await?;
                    if sessions.len() != 2 {
                        return Ok::<_, repository::RepositoryError>(Err(forbidden()));
                    }
                    let locked = tx
                        .query_opt(
                            "SELECT id FROM terminals WHERE id = $1 FOR UPDATE",
                            &[&bound.id],
                        )
                        .await?;
                    if locked.is_none()
                        || repository::session_binding::live_for_session(tx, target).await?
                            != Some(bound.id)
                        || !repository::get(tx, bound.id)
                            .await?
                            .is_some_and(|row| same_binding(&bound, &row))
                    {
                        return Ok(Err(unavailable()));
                    }
                    let routes = self.routes.read().ok();
                    if !routes
                        .as_ref()
                        .and_then(|slot| slot.as_ref())
                        .is_some_and(|live| Arc::ptr_eq(live, &route))
                        || ledger.host_cursor().map(|(epoch, _)| epoch)
                            != bound.host_epoch.as_deref()
                        || matches!(
                            ledger.read_for_delivery(&terminal_id),
                            ComposerRead::Blocked(BlockReason::Gap)
                        )
                    {
                        return Ok(Err(unavailable()));
                    }
                    ledger.release(&terminal_id);
                    Ok(Ok(()))
                })
                .await
                .map_err(|_| unavailable())??;
            Ok(terminal_id)
        })
    }
}
