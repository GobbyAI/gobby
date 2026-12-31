use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::process_identity::process_birth_identity;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::context_reuse::{self, Candidate, Scope, VerifiedContext};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::ports::recorded_cli_runs;
use gobby_terminals::WorkspaceRead;
use gobby_terminals::repository::{self, State, Terminal, session_binding};
use serde_json::Value;
use uuid::Uuid;

use super::{LocalCliProof, ProcessObservation, StartRow, TerminalBindOutcome, TerminalStore};
use crate::front_door::hook_execution::lanes::TurnComposer;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

mod proven_pane;
pub mod reported_pane;
pub use proven_pane::ProvenPane;

/// Database and composer services for the dormant, local SessionStart owner.
#[derive(Clone)]
pub struct NativeTerminalStore {
    pool: Arc<Pool>,
    machine: Uuid,
    status: StatusSink,
    turns: Arc<dyn TurnComposer>,
    raised_at: Option<DateTime<Utc>>,
    workspaces: Option<Arc<WorkspaceRead>>,
}

impl NativeTerminalStore {
    /// Share the store across requests. A clear submit that passes the bound-row recheck
    /// goes to `turns` once.
    pub fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        status: StatusSink,
        turns: Arc<dyn TurnComposer>,
    ) -> Self {
        Self {
            pool,
            machine,
            status,
            turns,
            raised_at: None,
            workspaces: None,
        }
    }

    /// Serve the one start the CLI raised `at`. A clear submit without it counts as raised when
    /// it is recorded.
    pub fn raised_at(mut self, at: DateTime<Utc>) -> Self {
        self.raised_at = Some(at);
        self
    }

    /// Announce the pane labels a rebind clears through `workspaces`.
    pub fn announcing_labels(mut self, workspaces: Arc<WorkspaceRead>) -> Self {
        self.workspaces = Some(workspaces);
        self
    }

    /// Announce the pane whose label `outcome` cleared once `tx` commits. The publish runs
    /// detached, as `SessionTerminals::announce_label`'s does, so the bind never waits for
    /// the workspace fence.
    fn announce_cleared(&self, tx: &Transaction<'_>, outcome: &session_binding::BindOutcome) {
        let (
            Some(workspaces),
            session_binding::BindOutcome::Bound {
                cleared_pane: Some(pane),
            },
        ) = (&self.workspaces, outcome)
        else {
            return;
        };
        let (workspaces, pane) = (Arc::clone(workspaces), *pane);
        tx.after_commit(Box::new(move || {
            tokio::spawn(async move { workspaces.publish_pane_label(pane).await });
            Ok(())
        }));
    }
}

impl TerminalStore for NativeTerminalStore {
    fn observe(&self, pid: u32) -> Option<ProcessObservation> {
        Some(ProcessObservation {
            birth: process_birth_identity(pid)?,
            tty: None,
        })
    }

    fn bind_verified<'a>(
        &'a self,
        row: &'a StartRow,
        terminal_id: Uuid,
        proof: &'a LocalCliProof,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>> {
        Box::pin(self.bind_locked(row, terminal_id, proof, &TERMINAL_OWNER_STATUSES))
    }

    fn bind_verified_expired<'a>(
        &'a self,
        row: &'a StartRow,
        terminal_id: Uuid,
        proof: &'a LocalCliProof,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>> {
        Box::pin(self.bind_locked(row, terminal_id, proof, OWN_EXPIRED))
    }

    fn clear_refused<'a>(
        &'a self,
        row: &'a StartRow,
        candidate: &'a Value,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            if row.machine_id != self.machine {
                return Ok(());
            }
            self.pool
                .transaction(None, async |tx| -> anyhow::Result<()> {
                    let mut terminal = candidate.as_str().and_then(|id| id.parse::<Uuid>().ok());
                    if !lock_run_owned_candidate(tx, &mut terminal).await? {
                        return Ok(());
                    }
                    let Some(context) = lock_admitted(tx, row, false, &TERMINAL_OWNER_STATUSES)
                        .await?
                        .flatten()
                        .and_then(parse_context)
                    else {
                        return Ok(());
                    };
                    if let Some(terminal_id) = terminal
                        && repository::get_for_update(tx, terminal_id)
                            .await?
                            .is_some_and(|terminal| {
                                terminal.session_id == Some(row.id) && in_scope(&terminal, row)
                            })
                    {
                        // Generic refusal preserves a scope-matched self-binding.
                        // Release requires evaluating that exact binding under lock.
                        return Ok(());
                    }
                    clear_context(tx, row, context, candidate, &self.status).await?;
                    Ok(())
                })
                .await
                .map_err(handler_error)
        })
    }

    fn scan<'a>(
        &'a self,
        row: &'a StartRow,
        limit: u32,
    ) -> BoxFut<'a, Result<Vec<Candidate>, HandlerError>> {
        Box::pin(async move {
            if row.machine_id != self.machine {
                return Ok(Vec::new());
            }
            self.pool
                .transaction(None, async |tx| -> anyhow::Result<_> {
                    Ok(context_reuse::scan(tx, scope(row), limit).await?)
                })
                .await
                .map_err(handler_error)
        })
    }

    fn expire_if_reused<'a>(
        &'a self,
        row: &'a StartRow,
        candidate: Candidate,
        terminal: Option<Uuid>,
        proof: &'a LocalCliProof,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            if row.machine_id != self.machine {
                return Ok(());
            }
            self.pool
                .transaction(None, async |tx| -> anyhow::Result<()> {
                    let mut terminal = terminal;
                    if !lock_run_owned_candidate(tx, &mut terminal).await? {
                        return Ok(());
                    }
                    context_reuse::expire(
                        tx,
                        scope(row),
                        candidate,
                        async || {
                            // Never wait on a sibling expiry or bind that already holds the caller.
                            if lock_admitted(tx, row, true, &TERMINAL_OWNER_STATUSES)
                                .await?
                                .is_none()
                            {
                                return Ok(None);
                            }
                            let terminal = if let Some(id) = terminal {
                                repository::get_for_update(tx, id)
                                    .await
                                    .map_err(DomainError::internal)?
                                    .filter(|terminal| bindable(terminal, row))
                            } else {
                                None
                            };
                            let shell = match &terminal {
                                Some(terminal) => observe_shell(terminal).await,
                                None => None,
                            };
                            let Some(cli) = verify_live_cli(proof).await else {
                                return Ok(None);
                            };
                            let terminal = terminal
                                .zip(shell)
                                .filter(|(_, (shell, birth, stamp))| {
                                    shares_controlling_tty(&cli, shell)
                                        && shell_birth_matches_host_stamp(*birth, *stamp)
                                })
                                .map(|(terminal, _)| terminal.id);
                            Ok(Some(VerifiedContext {
                                terminal,
                                tty: cli.tty,
                                pid: proof.pid,
                                started_at: cli.birth.created_at,
                            }))
                        },
                        self.status.clone(),
                    )
                    .await?;
                    Ok(())
                })
                .await
                .map_err(handler_error)
        })
    }

    fn record_bound_submit<'a>(
        &'a self,
        row: &'a StartRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            if row.machine_id != self.machine {
                return Ok(());
            }
            // The submit runs while the admitted row and its bound terminal stay locked, so
            // the binding it names is the one the recheck found.
            self.pool
                .transaction(None, async |tx| -> anyhow::Result<()> {
                    if lock_admitted(tx, row, false, &TERMINAL_OWNER_STATUSES)
                        .await?
                        .is_none()
                    {
                        return Ok(());
                    }
                    let Some(terminal) = session_binding::live_for_session(tx, row.id).await?
                    else {
                        return Ok(());
                    };
                    if bound_terminal(tx, row, terminal).await?.is_none() {
                        return Ok(());
                    }
                    self.turns
                        .clear_submit(
                            WakeBinding {
                                session: row.id,
                                scope: HookMutationScope {
                                    machine_id: row.machine_id,
                                    project_id: row.project_id,
                                },
                                source: row.source.as_str(),
                                external_id: &row.external_id,
                            },
                            self.raised_at.unwrap_or_else(Utc::now),
                        )
                        .await
                })
                .await
                .map_err(handler_error)
        })
    }
}

/// The one status [`TerminalStore::bind_verified_expired`] admits under the row lock.
const OWN_EXPIRED: &[&str] = &["expired"];

impl NativeTerminalStore {
    /// The verified bind under the admitted row's lock, for a row whose locked status is one
    /// of `statuses`. Holder, scope, proof and refusal checks are the same for every status.
    async fn bind_locked(
        &self,
        row: &StartRow,
        terminal_id: Uuid,
        proof: &LocalCliProof,
        statuses: &[&str],
    ) -> Result<TerminalBindOutcome, HandlerError> {
        if row.machine_id != self.machine {
            return Ok(TerminalBindOutcome::NoCandidate);
        }
        self.pool
            .transaction(None, async |tx| -> anyhow::Result<_> {
                let Some(stored) = lock_admitted(tx, row, false, statuses).await? else {
                    return Ok(TerminalBindOutcome::NoCandidate);
                };
                let Some(terminal) =
                    session_binding::lock_open_panes(tx, terminal_id, row.id, self.machine)
                        .await?
                        .filter(|terminal| in_scope(terminal, row))
                else {
                    return Ok(TerminalBindOutcome::NoCandidate);
                };
                let previous = terminal.session_id.filter(|id| *id != row.id);
                let held = if let Some(holder) = previous {
                    held_by_other(tx, holder, row.project_id, row.machine_id).await?
                } else {
                    false
                };
                let stored = stored.and_then(parse_context);
                let bindable = bindable(&terminal, row);
                // An orphaned pane's shell and CLI may still run. It takes no new binding, and
                // only a disproved terminal releases the one it has.
                let verification = if bindable || matches!(terminal.state, State::Orphaned) {
                    verify_terminal(proof, &terminal).await
                } else if verify_live_cli(proof).await.is_some() {
                    Verification::Refused
                } else {
                    Verification::Unavailable
                };
                match verification {
                    Verification::Unavailable => return Ok(TerminalBindOutcome::NoCandidate),
                    Verification::Refused => {
                        clear_evaluated_refusal(tx, row, &terminal, stored, proof, &self.status)
                            .await?;
                        return Ok(TerminalBindOutcome::NoCandidate);
                    }
                    Verification::Verified if !bindable => {
                        return Ok(TerminalBindOutcome::NoCandidate);
                    }
                    Verification::Verified => {}
                }
                if held {
                    return Ok(TerminalBindOutcome::HeldByAnother);
                }
                let outcome = session_binding::bind_session(
                    tx,
                    terminal.id,
                    row.id,
                    row.project_id,
                    previous,
                )
                .await?;
                self.announce_cleared(tx, &outcome);
                Ok(match outcome {
                    session_binding::BindOutcome::Bound { .. } => {
                        session_binding::release_other_open_panes(
                            tx,
                            terminal.id,
                            row.id,
                            self.machine,
                        )
                        .await?;
                        TerminalBindOutcome::Bound
                    }
                    session_binding::BindOutcome::Refused => {
                        clear_evaluated_refusal(tx, row, &terminal, stored, proof, &self.status)
                            .await?;
                        TerminalBindOutcome::NoCandidate
                    }
                })
            })
            .await
            .map_err(handler_error)
    }
}

fn handler_error(error: anyhow::Error) -> HandlerError {
    HandlerError::Handler {
        message: format!("SessionStart terminal effects: {error}"),
    }
}

fn scope(row: &StartRow) -> Scope {
    Scope {
        session: row.id,
        project: row.project_id,
        machine: row.machine_id,
    }
}

async fn lock_admitted(
    tx: &Transaction<'_>,
    row: &StartRow,
    skip_locked: bool,
    statuses: &[&str],
) -> Result<Option<Option<Value>>, DomainError> {
    let lock = if skip_locked {
        "FOR SHARE SKIP LOCKED"
    } else {
        "FOR UPDATE"
    };
    tx.query_opt(
        &format!(
            "SELECT terminal_context FROM sessions
         WHERE id = $1 AND project_id = $2 AND machine_id = $3 AND external_id = $4
           AND source = $5 AND session_type = 'terminal' AND status = ANY($6)
         {lock}"
        ),
        &[
            &row.id,
            &row.project_id,
            &row.machine_id,
            &row.external_id,
            &row.source.as_str(),
            &statuses,
        ],
    )
    .await
    .map_err(DomainError::internal)?
    .map(|locked| locked.try_get(0).map_err(DomainError::internal))
    .transpose()
}

async fn held_by_other(
    tx: &Transaction<'_>,
    holder: Uuid,
    project: Uuid,
    machine: Uuid,
) -> anyhow::Result<bool> {
    let previous = tx
        .query_opt(
            "SELECT status, terminal_context FROM sessions
         WHERE id = $1 AND project_id = $2 AND machine_id = $3 AND session_type = 'terminal'
         FOR SHARE SKIP LOCKED",
            &[&holder, &project, &machine],
        )
        .await?;
    let Some(previous) = previous else {
        return Ok(true);
    };
    let status: Option<String> = previous.try_get(0)?;
    let context: Option<Value> = previous.try_get(1)?;
    Ok(status
        .as_deref()
        .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
        && recorded_cli_runs(context.as_ref()))
}

fn bindable(terminal: &Terminal, row: &StartRow) -> bool {
    in_scope(terminal, row) && matches!(terminal.state, State::Pending | State::Live)
}

fn in_scope(terminal: &Terminal, row: &StartRow) -> bool {
    terminal.project_id == row.project_id
        && terminal.machine_id == row.machine_id
        && terminal.agent_run_id.is_none()
}

/// Run termination takes the pane before any session. Once locked, a run-owned
/// candidate is excluded from seat binding and process proof by the same ownership rule.
async fn lock_run_owned_candidate(
    tx: &Transaction<'_>,
    terminal: &mut Option<Uuid>,
) -> Result<bool, repository::RepositoryError> {
    let Some(id) = *terminal else {
        return Ok(true);
    };
    let Some(observed) = repository::get(tx, id)
        .await?
        .filter(|pane| pane.agent_run_id.is_some())
    else {
        return Ok(true);
    };
    let locked = repository::get_for_update(tx, id).await?;
    *terminal = None;
    Ok(locked.is_some_and(|pane| {
        pane.agent_run_id == observed.agent_run_id
            && pane.session_id == observed.session_id
            && pane.project_id == observed.project_id
            && pane.machine_id == observed.machine_id
    }))
}

async fn bound_terminal(
    tx: &Transaction<'_>,
    row: &StartRow,
    id: Uuid,
) -> anyhow::Result<Option<Terminal>> {
    Ok(repository::get_for_update(tx, id)
        .await?
        .filter(|terminal| bindable(terminal, row) && terminal.session_id == Some(row.id)))
}

fn parse_context(value: Value) -> Option<Value> {
    match value {
        Value::Object(_) => Some(value),
        Value::String(text) => serde_json::from_str(&text).ok(),
        _ => None,
    }
}

async fn clear_evaluated_refusal(
    tx: &Transaction<'_>,
    row: &StartRow,
    terminal: &Terminal,
    stored: Option<Value>,
    proof: &LocalCliProof,
    status: &StatusSink,
) -> anyhow::Result<()> {
    let Some(context) = stored else { return Ok(()) };
    // A delayed request can still prove its CLI after a newer start claims
    // the same terminal. The locked context pins the current PID and birth.
    let positive_number = |key| {
        let value = context.get(key)?;
        value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse().ok())
            .filter(|number| number.is_finite() && *number > 0.0)
    };
    if terminal.session_id != Some(row.id)
        || positive_number("parent_pid") != Some(f64::from(proof.pid))
        || positive_number("parent_create_time") != Some(proof.birth.created_at)
    {
        return Ok(());
    }
    clear_context(
        tx,
        row,
        context,
        &Value::String(terminal.id.to_string()),
        status,
    )
    .await?;
    tx.execute(
        "UPDATE terminals SET session_id = NULL, updated_at = now()
         WHERE id = $1 AND session_id = $2 AND ownership = 'gobby' AND agent_run_id IS NULL",
        &[&terminal.id, &row.id],
    )
    .await?;
    Ok(())
}

/// The caller holds the admitted session lock and, if present, the terminal lock.
async fn clear_context(
    tx: &Transaction<'_>,
    row: &StartRow,
    context: Value,
    candidate: &Value,
    status: &StatusSink,
) -> anyhow::Result<()> {
    let Value::Object(mut context) = context else {
        return Ok(());
    };
    if context.get("gobby_terminal_id") != Some(candidate) {
        return Ok(());
    }
    context.remove("gobby_terminal_id");
    context.remove("gobby_pane_ref");
    tx.execute(
        "UPDATE sessions SET terminal_context = $2, updated_at = now() WHERE id = $1",
        &[&row.id, &Value::Object(context)],
    )
    .await?;
    let session_id = row.id;
    let project_id = row.project_id;
    let status = status.clone();
    tx.after_commit(Box::new(move || {
        tracing::info!(
            target: "gobby.hooks",
            %session_id,
            reason = %"session_start_refused",
            "session pane context cleared"
        );
        status(StatusEffects {
            session_id,
            project_id,
            event: "session_updated",
            transition: None,
        });
        Ok(())
    }));
    Ok(())
}

/// Revalidate the request's admitted CLI birth around its OS terminal observation.
pub async fn verify_live_cli(proof: &LocalCliProof) -> Option<ProcessObservation> {
    let now = observe_process(proof.pid).await?;
    (now.birth == proof.birth).then_some(now)
}

pub(crate) enum Verification {
    Verified,
    Refused,
    Unavailable,
}

pub(crate) async fn verify_terminal(proof: &LocalCliProof, terminal: &Terminal) -> Verification {
    let Some((shell, birth, stamp)) = observe_shell(terminal).await else {
        return Verification::Unavailable;
    };
    let Some(cli) = verify_live_cli(proof).await else {
        return Verification::Unavailable;
    };
    if shell.tty.is_none() || cli.tty.is_none() {
        return Verification::Unavailable;
    }
    if shares_controlling_tty(&cli, &shell) && shell_birth_matches_host_stamp(birth, stamp) {
        Verification::Verified
    } else {
        Verification::Refused
    }
}

async fn observe_shell(terminal: &Terminal) -> Option<(ProcessObservation, f64, f64)> {
    let stored = terminal.process.as_ref()?;
    let pid = u32::try_from(stored.get("pgid")?.as_u64()?).ok()?;
    let started = stored.get("start_time")?.as_f64()?;
    let shell = observe_process(pid).await?;
    let birth = shell_epoch_birth(shell.birth.created_at).await?;
    (birth.is_finite() && birth > 0.0 && started.is_finite() && started > 0.0)
        .then_some((shell, birth, started))
}

#[cfg(target_os = "linux")]
async fn shell_epoch_birth(coarse_birth: f64) -> Option<f64> {
    // gcore adds process ticks to /proc/stat btime, which drops the fractional
    // boot epoch. Recover it for comparison with the host's wall-clock stamp.
    let stat = tokio::fs::read_to_string("/proc/stat").await.ok()?;
    let coarse_boot: f64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    let before = clock_seconds(libc::CLOCK_REALTIME)?;
    let elapsed = clock_seconds(libc::CLOCK_BOOTTIME)?;
    let after = clock_seconds(libc::CLOCK_REALTIME)?;
    corrected_shell_birth(coarse_birth, coarse_boot, before, elapsed, after)
}

#[cfg(target_os = "linux")]
fn clock_seconds(clock: libc::clockid_t) -> Option<f64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a writable timespec and the callers supply clock_gettime IDs.
    if unsafe { libc::clock_gettime(clock, &mut time) } != 0 {
        return None;
    }
    Some(time.tv_sec as f64 + time.tv_nsec as f64 / 1_000_000_000.0)
}

#[cfg(any(target_os = "linux", test))]
fn corrected_shell_birth(
    coarse_birth: f64,
    coarse_boot: f64,
    before: f64,
    elapsed: f64,
    after: f64,
) -> Option<f64> {
    // Reject a delayed or reversed sample and require both bounds to agree with
    // btime. A wall-clock step after the host stamp can also cause refusal.
    let span = after - before;
    let earliest = before - elapsed;
    let latest = after - elapsed;
    if !(0.0..=0.001).contains(&span)
        || !(coarse_boot..coarse_boot + 1.0).contains(&earliest)
        || !(coarse_boot..coarse_boot + 1.0).contains(&latest)
    {
        return None;
    }
    let ticks_since_boot = coarse_birth - coarse_boot;
    (ticks_since_boot.is_finite() && ticks_since_boot >= 0.0)
        .then_some(earliest + span / 2.0 + ticks_since_boot)
}

#[cfg(not(target_os = "linux"))]
async fn shell_epoch_birth(birth: f64) -> Option<f64> {
    Some(birth)
}

fn shell_birth_matches_host_stamp(birth: f64, host_stamp: f64) -> bool {
    // The host samples wall time after creating the child and its pane runtime.
    // The kernel birth must precede that stamp or be equal. A later birth can be
    // a reused pid, so the one-second tolerance applies only before the stamp.
    birth > 0.0 && (0.0..1.0).contains(&(host_stamp - birth))
}

async fn observe_process(pid: u32) -> Option<ProcessObservation> {
    let birth = process_birth_identity(pid)?;
    let tty = controlling_tty(pid).await;
    (process_birth_identity(pid)? == birth).then_some(ProcessObservation { birth, tty })
}

#[cfg(unix)]
async fn controlling_tty(pid: u32) -> Option<String> {
    let mut command = tokio::process::Command::new("/bin/ps");
    command
        .env_clear()
        .args(["-p", &pid.to_string(), "-o", "tty="])
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_millis(250), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let tty = std::str::from_utf8(&output.stdout).ok()?.trim();
    if tty.is_empty() || tty.starts_with('?') || tty.contains(char::is_whitespace) {
        return None;
    }
    #[cfg(target_os = "macos")]
    if let Some(suffix) = tty
        .strip_prefix('s')
        .filter(|suffix| suffix.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Some(format!("/dev/ttys{suffix}"));
    }
    Some(if tty.starts_with("/dev/") {
        tty.to_owned()
    } else {
        format!("/dev/{tty}")
    })
}

#[cfg(not(unix))]
async fn controlling_tty(_pid: u32) -> Option<String> {
    None
}

/// Compare the controlling terminals from two live OS observations.
pub fn shares_controlling_tty(cli: &ProcessObservation, shell: &ProcessObservation) -> bool {
    cli.tty
        .as_ref()
        .is_some_and(|tty| !tty.is_empty() && shell.tty.as_ref() == Some(tty))
}

#[cfg(test)]
pub(crate) mod tests;
