use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gobby_chat::ws_config::PersonaDelivery;
use gobby_chat::ws_heartbeat::caller_permits;
use gobby_core::admission::Caller;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_terminals::repository::{self, Backend, RepositoryError, State, Terminal};
use gobby_terminals::write::verified_submit::{VerifiedWrite, VerifiedWriteGuard};
use gobby_terminals::write::{
    Delivery, Kind, Origin, Outcome, Refusal, Runtime, Stage, Step, WriteFailure, WriteRequest,
};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::wake_host::TerminalRoute;

struct Guard<'a> {
    pool: &'a Pool,
    machine: Uuid,
    project: Uuid,
    session: Uuid,
    dispatched: AtomicBool,
    composer: Option<&'a Arc<Mutex<ComposerLedger>>>,
}

impl Guard<'_> {
    fn same_terminal(&self, terminal: &Terminal) -> bool {
        terminal.backend == Backend::Native
            && terminal.state == State::Live
            && terminal.machine_id == self.machine
            && terminal.project_id == self.project
            && terminal.session_id == Some(self.session)
    }
}

impl VerifiedWriteGuard for Guard<'_> {
    fn composer_ledger(&self) -> Option<Arc<Mutex<ComposerLedger>>> {
        self.composer.cloned()
    }

    fn allows<'a>(&'a self, terminal: &'a Terminal, _: VerifiedWrite) -> BoxFut<'a, bool> {
        Box::pin(async move { self.same_terminal(terminal) })
    }

    fn dispatch_guarded<'a>(
        &'a self,
        runtime: &'a dyn Runtime,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Option<Result<Delivery, WriteFailure>>> {
        Box::pin(async move {
            if !self.same_terminal(terminal) {
                return None;
            }
            let result = self
                .pool
                .fenced_transaction(None, async |tx| {
                    let allowed = tx.query_opt(
                    "SELECT 1 FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3
                       AND session_type = 'terminal' AND status = ANY($4) FOR SHARE",
                    &[&self.session, &self.project, &self.machine, &&TERMINAL_OWNER_STATUSES[..]],
                ).await?.is_some();
                    if !allowed {
                        return Ok::<_, RepositoryError>(None);
                    }
                    let Some(current) = repository::get_for_update(tx, terminal.id)
                        .await?
                        .filter(|current| self.same_terminal(current))
                    else {
                        return Ok(None);
                    };
                    self.dispatched.store(true, Ordering::Relaxed);
                    Ok(Some(
                        runtime
                            .write_with_composer(&current, step, self.composer_ledger())
                            .await,
                    ))
                })
                .await;
            match result {
                Ok(delivery) => delivery,
                Err(_) if self.dispatched.load(Ordering::Relaxed) => {
                    Some(Ok(Delivery::Uncertain {
                        detail: "Persona command delivery is unconfirmed".into(),
                    }))
                }
                Err(_) => None,
            }
        })
    }
}

pub(super) struct Ports<'a> {
    pub(super) pool: &'a Pool,
    pub(super) machine: Uuid,
    pub(super) route: &'a dyn TerminalRoute,
    pub(super) composer: Option<&'a Arc<Mutex<ComposerLedger>>>,
}

pub(super) async fn dispatch(
    ports: Ports<'_>,
    caller: &Caller,
    session_id: &str,
    terminal_id: &str,
    name: &str,
) -> PersonaDelivery {
    let Ports {
        pool,
        machine,
        route,
        composer,
    } = ports;
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return PersonaDelivery::Failed;
    }
    let (Ok(session), Ok(terminal_id)) = (session_id.parse::<Uuid>(), terminal_id.parse::<Uuid>())
    else {
        return PersonaDelivery::Failed;
    };
    let fence = pool.capture_fence();
    if !fence.is_armed_for(pool) {
        return PersonaDelivery::Failed;
    }
    fence
        .scope(async {
            let row = pool
                .fenced_transaction(None, async |tx| {
                    tx.query_opt(
                        "SELECT s.project_id FROM sessions s JOIN terminals t
                           ON t.session_id = s.id AND t.project_id = s.project_id
                          AND t.machine_id = s.machine_id
                         WHERE s.id = $1 AND s.machine_id = $2 AND s.session_type = 'terminal'
                           AND s.status = ANY($3) AND t.id = $4
                           AND t.backend = 'native' AND t.state = 'live'",
                        &[
                            &session,
                            &machine,
                            &&TERMINAL_OWNER_STATUSES[..],
                            &terminal_id,
                        ],
                    )
                    .await
                })
                .await;
            let Ok(Some(row)) = row else {
                return PersonaDelivery::Failed;
            };
            let project = row.get::<_, Uuid>(0);
            if !caller_permits(
                caller,
                Some(&project.to_string()),
                Some(&session.to_string()),
            ) {
                return PersonaDelivery::Failed;
            }
            let Some(route) = route.resolve() else {
                return PersonaDelivery::Failed;
            };
            let guard = Guard {
                pool,
                machine,
                project,
                session,
                dispatched: AtomicBool::new(false),
                composer,
            };
            let lease = route.coordinator.lock_verified_submit(terminal_id).await;
            let result = lease
                .write_guarded(
                    WriteRequest {
                        terminal_id,
                        action_key: format!("persona:{name}"),
                        origin: Origin::Automatic,
                        step: Step {
                            kind: Kind::Text,
                            payload: format!("/gobby persona {name}"),
                            submit: true,
                        },
                        lease: None,
                        idempotency_key: None,
                        fence: None,
                    },
                    &guard,
                )
                .await;
            delivery(result, guard.dispatched.load(Ordering::Relaxed))
        })
        .await
}

fn delivery(result: Result<Outcome, Refusal>, dispatched: bool) -> PersonaDelivery {
    match result {
        Ok(Outcome::Delivered) => PersonaDelivery::Delivered,
        Ok(Outcome::Uncertain { .. }) => PersonaDelivery::Unconfirmed,
        Err(Refusal::Write(failure)) if failure.stage == Stage::Partial => {
            PersonaDelivery::Unconfirmed
        }
        Err(Refusal::Repository(_)) if dispatched => PersonaDelivery::Unconfirmed,
        Ok(Outcome::Suppressed | Outcome::Quarantined) | Err(_) => PersonaDelivery::Failed,
    }
}
