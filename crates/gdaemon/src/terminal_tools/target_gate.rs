use std::sync::{Arc, OnceLock};

use gobby_agents::attention::AttentionStore;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::composer::{
    ComposerOperator, ComposerRelease, ComposerReleasePort, VerifiedComposerCaller, is_self_release,
};
use gobby_sessions::register::LIVE_STATUSES;
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::repository::{self, Terminal};
use gobby_terminals::write_api::Route;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::terminal_for_session;
use crate::state::TerminalRouteSlot;

#[cfg(unix)]
pub(super) mod foreground;
#[cfg(unix)]
mod host_effects;
#[cfg(unix)]
pub(super) mod input;

pub(crate) struct NativeTargetGate {
    pool: Arc<Pool>,
    routes: TerminalRouteSlot,
    ledger: OnceLock<Arc<Mutex<ComposerLedger>>>,
    attention: OnceLock<Arc<AttentionStore>>,
    #[cfg(unix)]
    home: OnceLock<std::path::PathBuf>,
    #[cfg(all(unix, test))]
    pub(super) test_io: OnceLock<Arc<dyn input::GateIo>>,
    #[cfg(test)]
    pub(crate) writer_waiting: tokio::sync::Notify,
}

impl NativeTargetGate {
    pub(crate) fn new(pool: Arc<Pool>, routes: TerminalRouteSlot) -> Arc<Self> {
        Arc::new(Self {
            pool,
            routes,
            ledger: OnceLock::new(),
            attention: OnceLock::new(),
            #[cfg(unix)]
            home: OnceLock::new(),
            #[cfg(all(unix, test))]
            test_io: OnceLock::new(),
            #[cfg(test)]
            writer_waiting: tokio::sync::Notify::new(),
        })
    }

    pub(crate) fn attach_ledger(&self, ledger: Arc<Mutex<ComposerLedger>>) -> bool {
        self.ledger.set(ledger).is_ok()
    }

    pub(crate) fn attach_attention(&self, attention: Arc<AttentionStore>) -> bool {
        self.attention.set(attention).is_ok()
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

    pub(crate) fn route(&self) -> Option<Arc<Route>> {
        self.routes.read().ok()?.clone()
    }

    #[cfg(unix)]
    pub(crate) fn set_home(&self, home: std::path::PathBuf) {
        let _ = self.home.set(home);
    }

    #[cfg(unix)]
    fn route_is_current(&self, route: &Arc<Route>) -> bool {
        self.routes
            .read()
            .is_ok_and(|slot| slot.as_ref().is_some_and(|live| Arc::ptr_eq(live, route)))
    }
}

pub(crate) fn same_binding(before: &Terminal, after: &Terminal) -> bool {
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
        "Composer release requires a verified live caller and a live bound target",
    )
    .with_detail(json!({"error_code": "forbidden"}))
}

impl ComposerRelease for NativeTargetGate {
    fn release_as_operator<'a>(
        &'a self,
        _operator: ComposerOperator,
        session_id: &'a str,
        unverified_header: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, DomainError>> {
        Box::pin(async move {
            if is_self_release(unverified_header, session_id) {
                return Err(forbidden());
            }
            self.release_target(session_id, None).await
        })
    }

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
            self.release_target(session_id, Some(caller)).await
        })
    }
}

impl NativeTargetGate {
    async fn release_target(
        &self,
        session_id: &str,
        caller: Option<VerifiedComposerCaller>,
    ) -> Result<String, DomainError> {
        let target = Uuid::parse_str(session_id).map_err(|_| no_live_terminal(session_id))?;
        let bound = terminal_for_session(&self.pool, session_id, None, "", None, false)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(|| no_live_terminal(session_id))?;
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
        let terminal_id = bound.id.to_string();
        self.pool
            .transaction(None, async |tx| {
                if let Err(refused) =
                    lock_binding(tx, target, caller.map(BindingCaller::from), &bound, async {
                        Ok(false)
                    })
                    .await?
                {
                    return Ok::<_, repository::RepositoryError>(Err(refused));
                }
                let mut ledger = shared.lock().await;
                let same_route = || self.route().is_some_and(|live| Arc::ptr_eq(&live, &route));
                if !same_route()
                    || ledger.host_cursor().map(|(epoch, _)| epoch) != bound.host_epoch.as_deref()
                {
                    return Ok(Err(unavailable()));
                }
                let read = ledger.tracked_read_for_delivery(&terminal_id);
                let retired = if read.is_some() {
                    crate::wake_host::retire_wake_submission_in(
                        tx,
                        self.attention.get().map(Arc::as_ref),
                        bound.id,
                        target,
                        None,
                    )
                    .await?
                } else {
                    false
                };
                if !same_route() {
                    return Err(TransactionError::Aborted.into());
                }
                if !retired
                    && matches!(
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
    }
}

struct BindingCaller {
    session: Uuid,
    project: Option<Uuid>,
}

impl From<VerifiedComposerCaller> for BindingCaller {
    fn from(caller: VerifiedComposerCaller) -> Self {
        Self {
            session: caller.session,
            project: Some(caller.project),
        }
    }
}

struct CallerBinding {
    project: Option<Uuid>,
    machine: Option<Uuid>,
}

struct LockedBinding {
    context: Option<Value>,
    caller: Option<CallerBinding>,
}

pub(crate) async fn lock_hook_binding(
    tx: &Transaction<'_>,
    target: Uuid,
    bound: &Terminal,
) -> Result<bool, repository::RepositoryError> {
    lock_binding(tx, target, None, bound, async { Ok(false) })
        .await
        .map(|result| result.is_ok())
}

/// Run termination locks its pane before sessions. An unowned pane follows seat
/// binding and locks after sessions. Ancestry also takes sorted session locks.
/// Ledger and dispatch callers hold the terminal writer lease first.
async fn lock_binding(
    tx: &Transaction<'_>,
    target: Uuid,
    caller: Option<BindingCaller>,
    bound: &Terminal,
    ancestry: impl Future<Output = Result<bool, repository::RepositoryError>>,
) -> Result<Result<(LockedBinding, bool), DomainError>, repository::RepositoryError> {
    let run_owned = bound.agent_run_id.is_some();
    if run_owned && !lock_expected_pane(tx, bound).await? {
        return Ok(Err(unavailable()));
    }
    let related = ancestry.await?;
    let caller_id = caller.as_ref().map(|principal| principal.session);
    let caller_project = caller.as_ref().and_then(|principal| principal.project);
    let sessions = tx
        .query(
            "SELECT id, project_id, machine_id, terminal_context FROM sessions
         WHERE ((id = $1 AND project_id = $2 AND machine_id = $3)
                OR (id = $4 AND ($5::uuid IS NULL OR project_id = $5)))
           AND status = ANY($6)
         ORDER BY id FOR UPDATE",
            &[
                &target,
                &bound.project_id,
                &bound.machine_id,
                &caller_id,
                &caller_project,
                &LIVE_STATUSES.as_slice(),
            ],
        )
        .await?;
    let caller = if let Some(caller) = caller {
        let Some(row) = sessions.iter().find(|row| {
            row.get::<_, Uuid>(0) == caller.session
                && caller
                    .project
                    .is_none_or(|project| row.get::<_, Uuid>(1) == project)
        }) else {
            return Ok(Err(forbidden()));
        };
        Some(CallerBinding {
            project: row.get(1),
            machine: row.get(2),
        })
    } else {
        None
    };
    let Some(session) = sessions.iter().find(|row| {
        row.get::<_, Uuid>(0) == target
            && row.get::<_, Uuid>(1) == bound.project_id
            && row.get::<_, Uuid>(2) == bound.machine_id
    }) else {
        return Ok(Err(no_live_terminal(&target.to_string())));
    };
    if (!run_owned && !lock_expected_pane(tx, bound).await?)
        || repository::session_binding::live_for_session(tx, target).await? != Some(bound.id)
    {
        return Ok(Err(unavailable()));
    }
    Ok(Ok((
        LockedBinding {
            context: session.try_get(3).map_err(TransactionError::from)?,
            caller,
        },
        related,
    )))
}

async fn lock_expected_pane(
    tx: &Transaction<'_>,
    expected: &Terminal,
) -> Result<bool, repository::RepositoryError> {
    Ok(repository::get_for_update(tx, expected.id)
        .await?
        .is_some_and(|row| {
            row.agent_run_id == expected.agent_run_id && same_binding(expected, &row)
        }))
}

fn no_live_terminal(session_id: &str) -> DomainError {
    DomainError::new(
        DomainErrorClass::Missing,
        format!("Session {session_id} has no live terminal"),
    )
    .with_detail(json!({"error_code": "no_live_terminal"}))
}
