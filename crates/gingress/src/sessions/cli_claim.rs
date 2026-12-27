//! The CLI claim decision for a machine-bearer hook.
//!
//! A machine-wide bearer names no session, so a hook that would create a session's row
//! or mint its credential must come from the CLI process that owns that session. The
//! caller resolves the claimant from the kernel socket table and passes it here as a
//! value; this module never inspects a process itself. A pid is reused, so only a pid
//! together with its start time names a process.
//!
//! Ownership is durable. A live terminal row stores its CLI, and an expired row that
//! stores this CLI comes back on its hook unless the CLI has moved to another session.
//! A deferred startup's mark may pin its CLI, and only that CLI's hook creates the row.
//! The first owner stands: another replaces it only after proving it dead, and the
//! replacement is a compare-and-swap, so of two racers one wins.
//!
//! A Codex thread run by the shared app-server worker is settled by the credential
//! owner, never here: [`Claimant`] has no shared-host form.

use gobby_core::route_family::BoxFut;
use serde_json::Value;

use super::coordinator::StartupKey;
use crate::pipeline::DispatchError;

/// The CLI process a startup proved: its pid and that process's start time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StartupPin {
    pub cli_pid: u32,
    pub cli_create_time: f64,
}

/// The attested process behind a hook, as the caller resolved it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Claimant {
    /// The daemon's own replay. It proves nothing and mints nothing.
    Daemon,
    /// A hook process whose parent CLI is missing or cannot be inspected.
    NoCli,
    /// A hook process and the stabilized CLI it runs under.
    Cli(StartupPin),
}

/// A CLI proven to own the hook's session. Only this module decides one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProvenCli {
    cli: StartupPin,
    displaced: Option<StartupPin>,
}

impl ProvenCli {
    pub fn cli_pid(&self) -> u32 {
        self.cli.cli_pid
    }

    pub fn create_time(&self) -> f64 {
        self.cli.cli_create_time
    }

    /// The dead CLI's pin that this start replaces, if it replaces one.
    pub fn displaced(&self) -> Option<StartupPin> {
        self.displaced
    }

    #[cfg(test)]
    pub(crate) fn for_test(cli_pid: u32, create_time: f64, displaced: Option<StartupPin>) -> Self {
        Self {
            cli: StartupPin {
                cli_pid,
                cli_create_time: create_time,
            },
            displaced,
        }
    }
}

/// Why a hook was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRefusal {
    /// No claimant was resolved, or none attests a live row.
    ClaimantUnverified,
    /// Another CLI owns the row or holds the pin.
    ClaimantMismatch,
    /// No startup pinned this CLI, and no row of its own came back.
    StartupUnpinned,
}

/// What a machine-bearer hook may do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClaimDecision {
    /// The hook runs and mints nothing.
    Unproven,
    /// The hook runs with its CLI stamped as the row's owner.
    Proven(ProvenCli),
    Refused(ClaimRefusal),
}

/// The newest live terminal row for a thread and the CLI it stores as owner.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalOwner {
    pub session_id: String,
    /// The stored `parent_pid`, when it is an integer that names a process.
    pub owner_pid: Option<u32>,
    /// The stored `parent_create_time`, exactly as stored.
    pub owner_create_time: Option<Value>,
}

/// The session owner's reads and the take-over write the decision needs.
pub trait CliClaimStore: Send + Sync {
    /// The thread's newest live terminal row on its machine.
    fn live_terminal<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<TerminalOwner>, DispatchError>>;

    /// The CLI the thread's unconsumed startup mark pins, if a mark pins one.
    fn startup_pin<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupPin>, DispatchError>>;

    /// The thread's newest row, when it is expired, stores `cli` as owner, and `cli`
    /// holds no live terminal row on the machine.
    fn own_expired_terminal<'a>(
        &'a self,
        key: StartupKey<'a>,
        cli: StartupPin,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>>;

    /// Swap `row`'s owner to `cli` if it is still `key`'s live terminal row and still
    /// stores the owner read; report whether this caller won the swap.
    fn take_over<'a>(
        &'a self,
        key: StartupKey<'a>,
        row: &'a TerminalOwner,
        cli: StartupPin,
    ) -> BoxFut<'a, Result<bool, DispatchError>>;
}

/// Brings an expired row back by session id and reports whether it is live again.
pub trait SessionRevival: Send + Sync {
    fn revive<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Result<bool, DispatchError>>;
}

/// Whether a recorded process is provably gone. A missing pid is gone, and so is one
/// whose process started at another time. A process that cannot be inspected, or a
/// record with no start time, counts as alive.
pub trait ProcessLiveness: Send + Sync {
    fn is_dead(&self, pid: u32, create_time: Option<f64>) -> bool;
}

/// The session owner's write of a startup pin.
pub trait StartupPinWriter: Send + Sync {
    /// Pin `pin` to the thread's existing mark; report whether the mark now holds it.
    /// Without `displaced` only an unpinned mark takes the pin. With it, the stored
    /// pin is replaced only if it is exactly `displaced`. No mark is ever created.
    fn pin_startup<'a>(
        &'a self,
        key: StartupKey<'a>,
        pin: StartupPin,
        displaced: Option<StartupPin>,
    ) -> BoxFut<'a, Result<bool, DispatchError>>;
}

/// Whether two create times name the same process, within the clock's resolution.
pub fn create_time_matches(actual: f64, recorded: f64) -> bool {
    (actual - recorded).abs() < 1.0
}

/// Whether `cli` is the process a row or mark stores, by pid and start time. A stored
/// start time that is not a number names no process.
pub fn same_process(cli: StartupPin, other_pid: u32, other_time: Option<&Value>) -> bool {
    cli.cli_pid == other_pid
        && other_time
            .and_then(Value::as_f64)
            .is_some_and(|recorded| create_time_matches(cli.cli_create_time, recorded))
}

/// Decide a machine-bearer hook for its attested claimant.
///
/// An unresolved claimant is refused. A daemon replay is unproven. A live row's owner
/// proceeds; a start from a new CLI takes over a row whose owner is proven dead; anyone
/// else is refused. With no live row, the pinned CLI proceeds; a start from any CLI may
/// pin the thread unless a live CLI holds the pin; a later hook with no pin is refused,
/// unless `revival` brings back an expired row that this CLI still owns, in which case
/// the hook is decided once more from the row as it then stands. The caller passes no
/// `revival` for a session end, which never brings a row back.
pub fn decide_cli_claim<'a>(
    store: &'a dyn CliClaimStore,
    liveness: &'a dyn ProcessLiveness,
    revival: Option<&'a dyn SessionRevival>,
    claimant: Option<Claimant>,
    key: StartupKey<'a>,
    start: bool,
) -> BoxFut<'a, Result<ClaimDecision, DispatchError>> {
    Box::pin(async move {
        let cli = match claimant {
            None => return Ok(ClaimDecision::Refused(ClaimRefusal::ClaimantUnverified)),
            Some(Claimant::Daemon) => return Ok(ClaimDecision::Unproven),
            Some(Claimant::NoCli) => None,
            Some(Claimant::Cli(cli)) => Some(cli),
        };
        let live = store.live_terminal(key).await?;
        let Some(cli) = cli else {
            // No CLI attests this hook: never mint, and never touch a live row.
            if live.is_some() {
                return Ok(ClaimDecision::Refused(ClaimRefusal::ClaimantUnverified));
            }
            tracing::warn!(
                source = key.source.as_str(),
                external_id = crate::log_identifier(key.external_id),
                "Hook mints nothing: its parent is missing or not inspectable"
            );
            return Ok(ClaimDecision::Unproven);
        };
        let proven = |displaced| Ok(ClaimDecision::Proven(ProvenCli { cli, displaced }));
        if let Some(live) = live {
            let Some(owner_pid) = live.owner_pid else {
                // A replay stored this row with no proven owner: its hooks run, and it
                // never mints.
                return Ok(ClaimDecision::Unproven);
            };
            let owner_time = live.owner_create_time.as_ref();
            if same_process(cli, owner_pid, owner_time) {
                return proven(None);
            }
            let owner_dead = liveness.is_dead(owner_pid, owner_time.and_then(Value::as_f64));
            if start && owner_dead && store.take_over(key, &live, cli).await? {
                tracing::info!(
                    source = key.source.as_str(),
                    external_id = key.external_id,
                    "Session rebound from its dead CLI"
                );
                return proven(None);
            }
            return Ok(refuse(
                ClaimRefusal::ClaimantMismatch,
                "another CLI owns the row",
                key,
            ));
        }
        let pin = store.startup_pin(key).await?;
        if pin.is_some_and(|pin| pins_same_process(cli, pin)) {
            return proven(None);
        }
        if !start {
            if pin.is_none() {
                if let Some(revival) = revival
                    && let Some(expired) = store.own_expired_terminal(key, cli).await?
                    && revival.revive(&expired).await?
                {
                    // An idle row expired while its CLI never left, and that CLI's hook
                    // brought it back. Another CLI's start may have registered the row
                    // meanwhile, so the hook is decided again from the row as it stands.
                    tracing::info!(
                        source = key.source.as_str(),
                        external_id = key.external_id,
                        "Session revived on a hook from its CLI"
                    );
                    return decide_cli_claim(store, liveness, None, claimant, key, start).await;
                }
                return Ok(refuse(
                    ClaimRefusal::StartupUnpinned,
                    "no startup pinned its CLI",
                    key,
                ));
            }
            return Ok(refuse(
                ClaimRefusal::ClaimantMismatch,
                "its startup pinned another CLI",
                key,
            ));
        }
        match pin {
            None => proven(None),
            Some(pin) if liveness.is_dead(pin.cli_pid, Some(pin.cli_create_time)) => {
                proven(Some(pin))
            }
            Some(_) => Ok(refuse(
                ClaimRefusal::ClaimantMismatch,
                "a live CLI holds its pin",
                key,
            )),
        }
    })
}

/// Whether `cli` is the process a startup pin names.
fn pins_same_process(cli: StartupPin, pin: StartupPin) -> bool {
    cli.cli_pid == pin.cli_pid && create_time_matches(cli.cli_create_time, pin.cli_create_time)
}

fn refuse(refusal: ClaimRefusal, reason: &str, key: StartupKey<'_>) -> ClaimDecision {
    tracing::warn!(
        source = key.source.as_str(),
        external_id = crate::log_identifier(key.external_id),
        reason,
        "Machine hook refused"
    );
    ClaimDecision::Refused(refusal)
}

#[cfg(test)]
mod tests;
