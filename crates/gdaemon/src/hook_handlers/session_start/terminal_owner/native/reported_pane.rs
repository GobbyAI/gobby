//! The pane a hook reports is stored only when the hook's own attested CLI is proven to sit in
//! it. A CLI may inherit the pane variables of another seat, as a background session does.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gobby_core::config::exact_key_default;
use gobby_core::postgres_pool::Transaction;
use gobby_core::process_identity::process_birth_identity;
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_sessions::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_terminals::native_seat::{ProbeError, SeatProbe, recorded_cli};
use gobby_terminals::repository::{self, State, Terminal, session_binding};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::{
    LocalCliProof, NativeTerminalStore, held_by_other, parse_context,
    shell_birth_matches_host_stamp, shell_epoch_birth,
};

const LIMIT_KEY: &str = "hooks.terminal_probe_timeout_ms";
const THREADS_KEY: &str = "hooks.terminal_probe_max_threads";
const TERMINAL_KEY: &str = "gobby_terminal_id";
/// The keys that name a pane. Neither is stored without a proof.
const PANE_KEYS: [&str; 2] = [TERMINAL_KEY, "gobby_pane_ref"];

/// Bounds the blocking threads all probes of this process hold together. A probe that ran over
/// its limit keeps its permit until its kernel read returns. Once every permit is held, a further
/// probe spends its limit waiting for one and starts no thread. The first probe configured sets
/// the number for the life of the process.
static PROBE_THREADS: OnceLock<Semaphore> = OnceLock::new();

/// The kernel reads behind a pane proof, and the time all of them together may take.
#[derive(Clone)]
pub struct PaneProbe {
    seat: Arc<dyn SeatProbe>,
    limit: Duration,
    threads: &'static Semaphore,
}

impl PaneProbe {
    #[cfg(test)]
    pub(super) fn configured_limit(&self) -> Duration {
        self.limit
    }

    /// `probe` under the configured `hooks.terminal_probe_timeout_ms` and
    /// `hooks.terminal_probe_max_threads`.
    pub fn configured(probe: Arc<dyn SeatProbe>, active_values: &Map<String, Value>) -> Self {
        let setting = |key: &str, most: u32, fallback: u32| {
            let bounded = |value: &Value| {
                let value = u32::try_from(value.as_u64()?).ok()?;
                (1..=most).contains(&value).then_some(value)
            };
            active_values
                .get(key)
                .and_then(bounded)
                .or_else(|| exact_key_default(key).and_then(bounded))
                .unwrap_or(fallback)
        };
        let limit = setting(LIMIT_KEY, 1000, 100);
        Self {
            seat: probe,
            limit: Duration::from_millis(limit.into()),
            threads: PROBE_THREADS
                .get_or_init(|| Semaphore::new(setting(THREADS_KEY, 16, 4) as usize)),
        }
    }

    /// Compares the controlling terminals of `cli` and `shell`.
    async fn prove(&self, cli: &LocalCliProof, shell: PaneShell) -> PaneProof {
        let cli = (cli.pid, cli.birth.created_at);
        let compare = async {
            let permit = self.threads.acquire().await.ok()?;
            let seat = Arc::clone(&self.seat);
            let (birth, same) = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                read_terminals(&*seat, cli, shell.pid)
            })
            .await
            .ok()?
            .ok()??;
            let birth = shell_epoch_birth(birth).await?;
            shell_birth_matches_host_stamp(birth, shell.started).then_some(same)
        };
        match tokio::time::timeout(self.limit, compare).await {
            Ok(Some(true)) => PaneProof::Same,
            Ok(Some(false)) => PaneProof::Different,
            Ok(None) | Err(_) => PaneProof::Unreadable,
        }
    }
}

/// The shell's start time, and whether it shares the CLI's controlling terminal. `None` when a
/// terminal is missing, or a pid no longer is the process it was.
fn read_terminals(
    probe: &dyn SeatProbe,
    (cli, born): (u32, f64),
    shell: u32,
) -> Result<Option<(f64, bool)>, ProbeError> {
    let started = probe.start_time(shell)?;
    let cli_tty = probe.terminal_facts(cli)?.tty;
    let shell_tty = probe.terminal_facts(shell)?.tty;
    // Read last, so that both terminals belong to the processes compared.
    let unchanged =
        (probe.start_time(cli)? - born).abs() < 1.0 && probe.start_time(shell)? == started;
    let (Some(cli_tty), Some(shell_tty)) = (cli_tty, shell_tty) else {
        return Ok(None);
    };
    let named = !cli_tty.is_empty() && !shell_tty.is_empty();
    Ok((unchanged && named).then(|| (started, cli_tty == shell_tty)))
}

/// What the kernel says about one CLI and one reported pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneProof {
    /// The CLI and the pane's shell share a controlling terminal.
    Same,
    /// Both terminals were read, both processes are the recorded ones, and the terminals differ.
    Different,
    /// Anything else, a probe over its limit included. It changes neither pane key.
    Unreadable,
}

/// The shell process a pane's host recorded.
#[derive(Clone, Copy, PartialEq)]
struct PaneShell {
    pid: u32,
    started: f64,
}

impl PaneShell {
    fn of(terminal: &Terminal) -> Option<Self> {
        let process = terminal.process.as_ref()?;
        Some(Self {
            pid: u32::try_from(process.get("pgid")?.as_u64()?).ok()?,
            started: process.get("start_time")?.as_f64()?,
        })
    }
}

/// The pane and the two processes a proof compared.
struct ProbedSeat {
    terminal: Uuid,
    shell: PaneShell,
    cli: LocalCliProof,
}

/// A proof and the facts it rests on, for the recheck inside the transaction that uses it.
pub struct ProbedPane {
    pub proof: PaneProof,
    seat: Option<ProbedSeat>,
}

/// The pane `context` names, or `None` when it names none or no valid id.
pub(super) fn reported_terminal(context: &Map<String, Value>) -> Option<Uuid> {
    context.get(TERMINAL_KEY)?.as_str()?.parse().ok()
}

/// `context` without the keys that name a pane.
pub(crate) fn without_pane(context: &Map<String, Value>) -> Map<String, Value> {
    let mut context = context.clone();
    context.retain(|key, _| !PANE_KEYS.contains(&key.as_str()));
    context
}

/// Whether `session` is bound to the open pane `terminal`.
fn holds(terminal: &Terminal, session: Uuid) -> bool {
    terminal.session_id == Some(session) && matches!(terminal.state, State::Pending | State::Live)
}

impl NativeTerminalStore {
    /// Proves the pane `reported` against `cli`, the hook's attested CLI, outside any
    /// transaction. `None` when `session` is bound to that pane already: nothing is probed.
    pub async fn probe_pane(
        &self,
        probe: &PaneProbe,
        session: Uuid,
        reported: Uuid,
        cli: Option<LocalCliProof>,
    ) -> anyhow::Result<Option<ProbedPane>> {
        // Its project does not matter: an inherited pane may belong to another one.
        let terminal = self
            .pool
            .transaction(None, async |tx| repository::get(tx, reported).await)
            .await?
            .filter(|terminal| terminal.machine_id == self.machine);
        if terminal.as_ref().is_some_and(|pane| holds(pane, session)) {
            return Ok(None);
        }
        let (Some(shell), Some(cli)) = (terminal.as_ref().and_then(PaneShell::of), cli) else {
            return Ok(Some(ProbedPane {
                proof: PaneProof::Unreadable,
                seat: None,
            }));
        };
        Ok(Some(ProbedPane {
            proof: probe.prove(&cli, shell).await,
            seat: Some(ProbedSeat {
                terminal: reported,
                shell,
                cli,
            }),
        }))
    }

    /// Merges `context` into the session in one transaction. The proof counts only while the row
    /// and the pane still are what was probed: `Same` stores and binds the pane, `Different`
    /// removes it from a row that names it, and otherwise neither pane key changes.
    pub async fn backfill_probed(
        &self,
        session: Uuid,
        scope: HookMutationScope,
        context: &Map<String, Value>,
        probed: ProbedPane,
    ) -> anyhow::Result<Option<SessionRow>> {
        let ids = [session];
        let rows = HookRows::new(&self.pool, &self.status, None, self.machine);
        let seat = probed
            .seat
            .as_ref()
            .filter(|_| probed.proof != PaneProof::Unreadable);
        self.pool
            .transaction(None, async |tx| -> anyhow::Result<_> {
                let Some(locked) =
                    session_rows(tx, SessionSelector::SessionIds(&ids), RowLock::ForUpdate)
                        .await?
                        .pop()
                        .filter(|row| {
                            row.machine_id == scope.machine_id && row.project_id == scope.project_id
                        })
                else {
                    return Ok(None);
                };
                let pane = match seat {
                    Some(seat) => {
                        let open = session_binding::lock_open_panes(
                            tx,
                            seat.terminal,
                            session,
                            self.machine,
                        )
                        .await?;
                        // A run-owned pane is never bound here, so it is read without a lock.
                        let pane = match open {
                            None => repository::get(tx, seat.terminal).await?,
                            open => open,
                        };
                        pane.filter(|pane| {
                            PaneShell::of(pane) == Some(seat.shell)
                                && process_birth_identity(seat.cli.pid).as_ref()
                                    == Some(&seat.cli.birth)
                        })
                        .map(|pane| (pane, &seat.cli))
                    }
                    None => None,
                };
                if let Some((pane, cli)) = &pane
                    && probed.proof == PaneProof::Same
                {
                    let stored = rows
                        .backfill_terminal_context_in(tx, session, context, &locked)
                        .await?;
                    if let Some(row) = &stored {
                        self.bind_proven(tx, row, pane, cli).await?;
                    }
                    return Ok(stored);
                }
                let incoming = without_pane(context);
                // Another hook may have proven and bound the pane since the probe.
                let refused =
                    pane.filter(|(pane, _)| !holds(pane, session))
                        .and_then(|(pane, _)| {
                            let stored = parse_context(locked.terminal_context.clone()?)?;
                            let stored = stored.as_object()?;
                            (reported_terminal(stored) == Some(pane.id))
                                .then(|| without_pane(stored))
                        });
                let Some(mut kept) = refused else {
                    return Ok(rows
                        .backfill_terminal_context_in(tx, session, &incoming, &locked)
                        .await?);
                };
                kept.extend(incoming.into_iter().filter(|(_, value)| !value.is_null()));
                let stored = rows.replace_terminal_context_in(tx, session, &kept).await?;
                if stored.is_some() {
                    tx.after_commit(Box::new(move || {
                        tracing::info!(
                            target: "gobby.hooks",
                            session_id = %session,
                            reason = %"backfill_different_tty",
                            "session pane context cleared"
                        );
                        Ok(())
                    }));
                }
                Ok(stored)
            })
            .await
    }

    /// Binds the proven `pane` to `row` when `cli` is the CLI a live terminal row records and no
    /// other live session holds the pane, then releases the other open panes `row` still holds.
    /// A pane of another project or of an agent run is stored and not bound.
    async fn bind_proven(
        &self,
        tx: &Transaction<'_>,
        row: &SessionRow,
        pane: &Terminal,
        cli: &LocalCliProof,
    ) -> anyhow::Result<()> {
        let records_cli = row
            .terminal_context
            .clone()
            .and_then(parse_context)
            .as_ref()
            .and_then(Value::as_object)
            .and_then(recorded_cli)
            .is_some_and(|(pid, born)| pid == cli.pid && (born - cli.birth.created_at).abs() < 1.0);
        let live = row
            .status
            .as_deref()
            .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status));
        if !records_cli || !live || pane.agent_run_id.is_some() {
            return Ok(());
        }
        let previous = pane.session_id.filter(|holder| *holder != row.id);
        if let Some(holder) = previous
            && held_by_other(tx, holder, row.project_id, row.machine_id).await?
        {
            return Ok(());
        }
        let outcome =
            session_binding::bind_session(tx, pane.id, row.id, row.project_id, previous).await?;
        self.announce_cleared(tx, &outcome);
        if outcome != session_binding::BindOutcome::Refused {
            session_binding::release_other_open_panes(tx, pane.id, row.id, self.machine).await?;
        }
        Ok(())
    }
}
