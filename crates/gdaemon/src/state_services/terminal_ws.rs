//! The terminal WebSocket family's effects, for either owner of the terminal host.

use super::terminal_effects;
use crate::family_start::ProcessFamilies;
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;
use gobby_agents::terminal_turn_observer::{ObservedTerminalSession, observer_channel};
use gobby_agents::turn::DatabaseTurnReducer;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::Pool;
use gobby_terminals::control::Snapshot;
use gobby_terminals::family::SupervisorMode;
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::repository::{self, Terminal};
use gobby_terminals::write::BoxFuture;
use gobby_terminals::write_api::Route;
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream,
    HOST_UPGRADE_BUDGET, HostAttach, Locator, TerminalEffects, TerminalHandle, TerminalLease,
    owner_write,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

// Ownership switches only when the terminal observer activation is landed.
const TERMINAL_TURN_OBSERVER_ACTIVE: bool = false;

/// Whether this daemon serves the terminal WebSocket family. The owner of the host always
/// does, because Python cannot reach that host.
pub(super) fn serves_terminal_ws(families: &ProcessFamilies, mode: SupervisorMode) -> bool {
    mode == SupervisorMode::Owner
        || families.activation.iter().any(|entry| {
            entry.backend == RouteBackend::Native
                && entry.family.name() == gobby_terminals::FAMILY_NAME
        })
}

pub(super) fn bind_terminal_ws(
    families: &ProcessFamilies,
    host: Option<HostAttach>,
    owner: Option<Arc<Route>>,
    turn_authority: Option<(Arc<Pool>, Uuid)>,
) -> Option<Arc<TerminalHandle>> {
    let handle = families.ctx.extension::<TerminalHandle>()?;
    let pool = families.ctx.serve_pool()?;
    // The worker serves no operation on a host that this daemon owns.
    let ops = match owner {
        Some(_) => None,
        None => families.ctx.extension::<WorkerOps>(),
    };
    let effects = Arc::new(TerminalWsEffects {
        pool,
        host,
        ops,
        #[cfg(unix)]
        native_gate: owner.as_ref().and_then(|_| families.ctx.extension()),
    });
    let lease = if let Some(route) = &owner {
        // One lock per terminal orders the viewers' input with every other write.
        TerminalLease::over_registry(effects, Arc::clone(route.coordinator().leases()))
    } else if TERMINAL_TURN_OBSERVER_ACTIVE && let Some((pool, machine)) = turn_authority {
        let lookup_pool = Arc::clone(&pool);
        let (observer, consume) = observer_channel(
            Arc::new(move |terminal| {
                let pool = Arc::clone(&lookup_pool);
                Box::pin(async move { observe_bound_session(&pool, machine, terminal).await })
            }),
            Arc::new(DatabaseTurnReducer::new(
                pool,
                gobby_sessions::status_sink(&families.ctx),
            )),
        );
        TerminalLease::with_turn_observer(effects, Arc::new(observer), tokio::spawn(consume))
    } else {
        TerminalLease::new(effects)
    };
    handle.bind(lease);
    Some(handle)
}

async fn observe_bound_session(
    pool: &Pool,
    machine: Uuid,
    terminal_id: Uuid,
) -> Option<ObservedTerminalSession> {
    pool.read_snapshot(async |tx| -> anyhow::Result<_> {
        let Some(terminal) = repository::get(tx, terminal_id).await? else {
            return Ok(None);
        };
        if terminal.machine_id != machine || terminal.state != repository::State::Live {
            return Ok(None);
        }
        let Some(session_id) = terminal.session_id else {
            return Ok(None);
        };
        let Some(session) = gobby_sessions::store::session_row(tx, session_id).await? else {
            return Ok(None);
        };
        if session.machine_id != machine || session.project_id != terminal.project_id {
            return Ok(None);
        }
        Ok(Some(ObservedTerminalSession {
            session_id,
            source: session.source,
            active: session.status.as_deref() == Some("active"),
        }))
    })
    .await
    .ok()
    .flatten()
}

/// `ATTACH_HISTORY_LINES` in Python's `config/terminals.py`.
pub(super) const ATTACH_HISTORY_LINES: usize = 500;

pub(super) struct TerminalWsEffects<C = WorkerLink> {
    pub(super) pool: Arc<Pool>,
    /// Absent when the terminal host is disabled.
    pub(super) host: Option<HostAttach>,
    pub(super) ops: Option<Arc<WorkerOps<C>>>,
    /// The native host's owner operations, bound only while this daemon owns the host.
    #[cfg(unix)]
    pub(super) native_gate: Option<Arc<crate::terminal_tools::target_gate::NativeTargetGate>>,
}

impl<C: WorkerChannel + Send + 'static> TerminalEffects for TerminalWsEffects<C> {
    fn operator_write<'a>(
        &'a self,
        held: &'a tokio::sync::OwnedMutexGuard<()>,
        terminal: &'a Terminal,
        request: &'a gobby_terminals::ws::OperatorWrite,
    ) -> BoxFuture<
        'a,
        Result<gobby_terminals::turn_observer::OperatorWriteOutcome, EffectUnavailable>,
    > {
        Box::pin(async move {
            #[cfg(unix)]
            if let Some(gate) = &self.native_gate {
                let route = gate.route().ok_or(EffectUnavailable)?;
                return Ok(owner_write(route.coordinator(), held, terminal, request).await);
            }
            #[cfg(not(unix))]
            let _ = held;
            let ops = self.leased_ops();
            Ok(terminal_effects::operator(ops.as_ref(), terminal, request).await)
        })
    }

    fn authority_lost(&self) -> bool {
        self.pool.authority_lost()
    }

    // The reads below take a read-only snapshot, so they still answer after a lost lease.
    fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        Box::pin(async move {
            self.pool
                .read_snapshot(async |tx| repository::get(tx, id).await)
                .await
                .map_err(|_| EffectUnavailable)
        })
    }

    fn machine_owner(
        &self,
        machine: Uuid,
    ) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        Box::pin(async move {
            self.pool
                .read_snapshot(async |tx| {
                    let row = tx
                        .query_opt(
                            "SELECT owner_user_id FROM machines WHERE id = $1",
                            &[&machine],
                        )
                        .await?;
                    anyhow::Ok(row.map(|owner| owner.try_get(0)).transpose()?)
                })
                .await
                .map_err(|_| EffectUnavailable)
        })
    }

    fn locate<'a>(
        &'a self,
        terminal: &'a Terminal,
    ) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        Box::pin(async move {
            let host = self
                .host
                .as_ref()
                .ok_or(AttachFailure::RuntimeUnavailable)?;
            host.locate(terminal).await
        })
    }

    fn open<'a>(
        &'a self,
        locator: &'a Locator,
        encoding: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        Box::pin(async move {
            let host = self.host.as_ref().ok_or(AttachFailure::ProxyUnavailable)?;
            host.open(locator, encoding).await
        })
    }

    fn history<'a>(
        &'a self,
        terminal: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        Box::pin(async move {
            let host = self.host.as_ref().ok_or(EffectUnavailable)?;
            let lines = self.history_lines().await.map_err(|_| EffectUnavailable)?;
            host.history(terminal, lines).await
        })
    }

    fn create(&self, request: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        Box::pin(async move {
            let params = json!({
                "project_id": request.project_id,
                "rows": request.rows,
                "cols": request.cols,
                "cwd": request.cwd,
                "command": request.command,
                "terminal_theme": request.terminal_theme,
            });
            let answer = self.effect("spawn_web_terminal", params).await;
            let outcome = answer.and_then(|answer| {
                serde_json::from_value::<Spawned>(answer).map_err(|_| UNREADABLE.to_owned())
            });
            match outcome {
                Ok(spawned) => CreateOutcome {
                    terminal_id: spawned.terminal_id,
                    success: spawned.success,
                    error: spawned.error,
                    error_detail: spawned.error_detail,
                },
                Err(reason) => CreateOutcome {
                    terminal_id: None,
                    success: false,
                    error: None,
                    error_detail: Some(reason),
                },
            }
        })
    }

    fn kill<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            #[cfg(unix)]
            if let Some(gate) = &self.native_gate {
                return gate
                    .terminate_on_host(terminal)
                    .await
                    .map_err(|_| UNPROVEN_STOP.to_owned());
            }
            let params = json!({"terminal_id": terminal.id});
            let answer = self.effect("terminate_terminal", params).await?;
            let killed: Killed =
                serde_json::from_value(answer).map_err(|_| UNREADABLE.to_owned())?;
            killed.error.map_or(Ok(killed.killed), Err)
        })
    }

    fn inventory(
        &self,
        query: gobby_terminals::inventory::InventoryQuery,
    ) -> BoxFuture<'_, Result<gobby_terminals::inventory::InventoryPage, EffectUnavailable>> {
        Box::pin(async move {
            self.pool
                .read_snapshot(async |tx| repository::inventory(tx, query).await)
                .await
                .map_err(|_| EffectUnavailable)
        })
    }

    fn inventory_metadata<'a>(
        &'a self,
        rows: &'a [Terminal],
    ) -> BoxFuture<'a, std::collections::HashMap<Uuid, gobby_terminals::inventory::InventoryMetadata>>
    {
        Box::pin(async move {
            use gobby_terminals::inventory::InventoryMetadata;

            let Some(host) = &self.host else {
                return Default::default();
            };
            let locators = host.inventory_locators(rows).await;
            let pids: serde_json::Map<_, _> = locators
                .iter()
                .filter_map(|(id, (_, pid))| Some((id.to_string(), json!((*pid)?))))
                .collect();
            let mut metadata: std::collections::HashMap<Uuid, InventoryMetadata> =
                Default::default();
            if !pids.is_empty()
                && let Ok(reply) = self
                    .invoke("terminal_inventory_processes", json!({"pids": pids}))
                    .await
            {
                metadata = serde_json::from_value(reply).unwrap_or_default();
            }
            locators
                .into_iter()
                .map(|(id, (locator, _))| {
                    let mut item = metadata.remove(&id).unwrap_or_default();
                    item.locator = Some(locator);
                    (id, item)
                })
                .collect()
        })
    }

    fn resize<'a>(
        &'a self,
        terminal: &'a Terminal,
        rows: u16,
        cols: u16,
    ) -> BoxFuture<'a, Result<(), EffectUnavailable>> {
        Box::pin(async move {
            #[cfg(unix)]
            if self.native_gate.is_some() {
                let host = self.host.as_ref().ok_or(EffectUnavailable)?;
                return host.resize(terminal, rows, cols).await;
            }
            let params = json!({
                "terminal_id": terminal.id,
                "host_epoch": terminal.host_epoch,
                "attempt_generation": terminal.attempt_generation,
                "rows": rows,
                "cols": cols,
            });
            match self.effect("resize_terminal", params).await {
                Ok(reply) if reply["applied"] == true => Ok(()),
                Ok(_) => {
                    tracing::warn!(terminal_id = %terminal.id, "terminal resize refused");
                    Err(EffectUnavailable)
                }
                Err(_) => {
                    tracing::warn!(terminal_id = %terminal.id, "terminal resize worker failed");
                    Err(EffectUnavailable)
                }
            }
        })
    }

    fn record_dimensions_for<'a>(
        &'a self,
        terminal: &'a Terminal,
        rows: u16,
        cols: u16,
    ) -> BoxFuture<'a, Result<(), EffectUnavailable>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| {
                    repository::record_dimensions(tx, terminal, rows, cols).await
                })
                .await
                .map_err(|_| EffectUnavailable)
        })
    }

    fn reopen_window(&self) -> Duration {
        self.host
            .as_ref()
            .map_or(HOST_UPGRADE_BUDGET, HostAttach::reopen_window)
    }
}

const UNREADABLE: &str = "the worker's answer is unreadable";
#[cfg(unix)]
const UNPROVEN_STOP: &str = "the terminal host did not confirm the stop";

/// The answer of the `spawn_web_terminal` worker op.
#[derive(serde::Deserialize)]
struct Spawned {
    success: bool,
    terminal_id: Option<Uuid>,
    error: Option<String>,
    error_detail: Option<String>,
}

/// The answer of the `terminate_terminal` worker op.
#[derive(serde::Deserialize)]
struct Killed {
    killed: bool,
    error: Option<String>,
}
