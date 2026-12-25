//! Which Codex TUI a shared host's thread belongs to.
//!
//! The hooks of every thread on a shared host are children of one worker, so the process tree
//! names no TUI. The daemon's own records and the kernel's process table decide instead: the TUI
//! the thread's row records, the one TUI whose command line resumes the thread, or the TUI whose
//! `/clear` started it. Anything unread, ambiguous or owned elsewhere proves no seat.

use std::path::PathBuf;

use gobby_core::process_identity::table::start_time;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::sessions::cli_claim::create_time_matches;
use gobby_ingress::sessions::seat_search::{Seat, SeatOwner};

/// What the thread's hook is, as far as the choice of a seat depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeatHook {
    /// A SessionStart from anything but `/clear`.
    Start,
    /// A SessionStart from `/clear`.
    Clear,
    Prompt,
    /// Any other hook. It reads the recorded TUI and never scans the process table.
    Other,
}

/// The seat decision of one hook.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ThreadSeat {
    Proven(Seat),
    Unproven,
    /// A prompt's thread is named by a TUI other than the one its row records.
    Mismatch,
}

impl ThreadSeat {
    pub fn proven(self) -> Option<Seat> {
        match self {
            Self::Proven(seat) => Some(seat),
            Self::Unproven | Self::Mismatch => None,
        }
    }
}

/// One live process named `codex`, a shared host included.
#[derive(Clone, Debug)]
pub struct CodexProcess {
    pub seat: Seat,
    /// `None` when the live process cannot be read.
    pub argv: Option<Vec<String>>,
    pub cwd: PathBuf,
    pub codex_parent: bool,
    /// Whether it runs as the daemon's own user, or `None` when its user cannot be read.
    pub own_user: Option<bool>,
}

/// One admitted hook of a thread on the shared host `host_pid`.
#[derive(Clone, Copy, Debug)]
pub struct ThreadSeatRequest<'a> {
    pub thread_id: &'a str,
    pub hook: SeatHook,
    pub host_pid: u32,
    /// The TUI the thread's own row records.
    pub recorded: Option<Seat>,
}

/// The last session a pane was bound to. Moving that session away or deleting it keeps this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastBound {
    Nobody,
    ThisThread,
    Another,
}

/// The binding record of one pane. Both times are Unix seconds, like a TUI's start time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaneBinding {
    pub last: LastBound,
    pub created: f64,
    pub changed: f64,
}

/// The facts a decision reads, each from the kernel or the hub.
pub trait ThreadSeatFacts: Sync {
    /// Whether the process with this pid and birth still runs.
    fn is_live(&self, seat: Seat) -> bool;

    /// Every live `codex` process, or `None` when the table cannot be read whole.
    fn processes(&self) -> BoxFut<'_, Option<Vec<CodexProcess>>>;

    /// Who else records this TUI: any Codex row but the thread's own, whatever its status.
    fn other_owner<'a>(
        &'a self,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>>;

    /// What the pane that shows this TUI was last bound to, or `None` when no pane shows it.
    fn pane_binding<'a>(
        &'a self,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<Option<PaneBinding>, DispatchError>>;

    /// Whether the clear proof names this TUI as the thread's seat.
    fn proves_clear<'a>(
        &'a self,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<bool, DispatchError>>;
}

const MANAGED_HOST: &str = "--managed-daemon";
const APP_SERVER: &str = "app-server";

/// Codex options that take no value.
const FLAGS: [&str; 6] = [
    "--all",
    "--dangerously-bypass-approvals-and-sandbox",
    "--full-auto",
    "--no-alt-screen",
    "--oss",
    "--search",
];

/// Codex options that take exactly one value.
const VALUED: [&str; 18] = [
    "--add-dir",
    "--ask-for-approval",
    "--cd",
    "--config",
    "--disable",
    "--enable",
    "--local-provider",
    "--model",
    "--profile",
    "--remote",
    "--remote-auth-token-env",
    "--sandbox",
    "-C",
    "-a",
    "-c",
    "-m",
    "-p",
    "-s",
];

/// An option that may or may not take the argument after it.
struct UnknownOption;

/// The next argument that is no option and no option's value.
fn next_positional<'a>(
    arguments: &mut impl Iterator<Item = &'a String>,
) -> Result<Option<&'a str>, UnknownOption> {
    while let Some(argument) = arguments.next() {
        let argument = argument.as_str();
        if !argument.starts_with('-') {
            return Ok(Some(argument));
        }
        if VALUED.contains(&argument) {
            arguments.next();
        } else if !FLAGS.contains(&argument)
            && !(argument.starts_with("--") && argument.contains('='))
        {
            return Err(UnknownOption);
        }
    }
    Ok(None)
}

/// Whether this command line resumes the thread, or `None` when it holds the thread's id and
/// cannot be read far enough to say.
fn resumes(argv: &[String], thread_id: &str) -> Option<bool> {
    if !argv.iter().any(|argument| argument == thread_id) {
        return Some(false);
    }
    let mut arguments = argv.iter().skip(1);
    let subcommand = next_positional(&mut arguments).ok()?;
    if subcommand != Some("resume") {
        return Some(false);
    }
    Some(next_positional(&mut arguments).ok()? == Some(thread_id))
}

/// Each value this command line gives `option`; a missing one is empty.
fn option_values<'a>(argv: &'a [String], option: &str) -> Vec<&'a str> {
    argv.iter()
        .enumerate()
        .filter_map(|(index, argument)| match argument.strip_prefix(option)? {
            "" => Some(argv.get(index + 1).map_or("", String::as_str)),
            rest => rest.strip_prefix('='),
        })
        .collect()
}

/// The `--remote` values of a TUI on this host: the socket it listens on, or none for the one
/// managed host. `None` when the host cannot be told apart from another.
fn host_remotes<'a>(processes: &[(Seat, &'a [String], bool)], pid: u32) -> Option<Vec<&'a str>> {
    let managed = |argv: &[String]| argv.iter().any(|argument| argument == MANAGED_HOST);
    let (_, argv, _) = processes.iter().find(|(seat, ..)| seat.pid == pid)?;
    if managed(argv) {
        let hosts = processes.iter().filter(|(_, argv, _)| managed(argv));
        return (hosts.count() == 1).then(Vec::new);
    }
    let listens = option_values(argv, "--listen");
    matches!(listens.as_slice(), [socket] if socket.starts_with("unix://")).then_some(listens)
}

/// Whether the kernel still runs the process with this pid and birth.
pub(crate) fn is_running(seat: Seat) -> bool {
    start_time(seat.pid).is_some_and(|birth| create_time_matches(birth, seat.create_time))
}

fn same_seat(left: Seat, right: Seat) -> bool {
    left.pid == right.pid && create_time_matches(left.create_time, right.create_time)
}

/// Each TUI on the shared host `host_pid` with its command line, or `None` when a process that
/// cannot be read, or whose user is unknown, may be one.
fn host_tuis(processes: &[CodexProcess], host_pid: u32) -> Option<Vec<(Seat, &[String])>> {
    let own = processes
        .iter()
        .filter(|process| process.own_user != Some(false))
        .map(|process| {
            process.own_user?;
            Some((process.seat, process.argv.as_deref()?, process.codex_parent))
        })
        .collect::<Option<Vec<_>>>()?;
    let remotes = host_remotes(&own, host_pid)?;
    let tuis = own.into_iter().filter(|(_, argv, codex_parent)| {
        !codex_parent
            && !argv
                .iter()
                .any(|argument| argument == APP_SERVER || argument == "--no-daemon")
            && option_values(argv, "--remote") == remotes
    });
    Some(tuis.map(|(seat, argv, _)| (seat, argv)).collect())
}

/// Every TUI on the shared host `host_pid`, or `None` when they cannot all be told.
pub(crate) fn host_windows(processes: &[CodexProcess], host_pid: u32) -> Option<Vec<Seat>> {
    let tuis = host_tuis(processes, host_pid)?;
    Some(tuis.into_iter().map(|(seat, _)| seat).collect())
}

/// Whether the record of a TUI's pane allows that the TUI still shows the thread its command
/// line names. It does not once the pane was bound to another session after the TUI started, nor
/// when the record is younger than the TUI and was never bound: it cannot say what came before.
/// Equal times are unclear and count against it.
fn fits_command_line(tui: Seat, binding: PaneBinding) -> bool {
    match binding.last {
        LastBound::ThisThread => true,
        LastBound::Another => binding.changed < tui.create_time,
        LastBound::Nobody => binding.created < tui.create_time,
    }
}

/// Decides the seat of one hook's thread.
pub async fn resolve(
    request: ThreadSeatRequest<'_>,
    facts: &dyn ThreadSeatFacts,
) -> Result<ThreadSeat, DispatchError> {
    let recorded = request.recorded.filter(|seat| facts.is_live(*seat));
    if request.hook == SeatHook::Other {
        return Ok(recorded.map_or(ThreadSeat::Unproven, ThreadSeat::Proven));
    }
    let Some(processes) = facts.processes().await else {
        return Ok(ThreadSeat::Unproven);
    };
    let Some(tuis) = host_tuis(&processes, request.host_pid) else {
        return Ok(ThreadSeat::Unproven);
    };

    let mut named = Vec::new();
    for (seat, argv) in &tuis {
        match resumes(argv, request.thread_id) {
            Some(true) => named.push(*seat),
            Some(false) => {}
            None => return Ok(ThreadSeat::Unproven),
        }
    }
    match (named.as_slice(), recorded) {
        ([seat], Some(recorded)) if same_seat(*seat, recorded) => {
            return Ok(ThreadSeat::Proven(*seat));
        }
        ([_], Some(_)) if request.hook == SeatHook::Prompt => return Ok(ThreadSeat::Mismatch),
        ([seat], _) => {
            // A failed read counts as an owner, and as a pane bound elsewhere.
            let owner = facts
                .other_owner(request.thread_id, *seat)
                .await
                .inspect_err(|reason| {
                    tracing::warn!(%reason, "The owners of a Codex TUI cannot be read");
                });
            if !matches!(owner, Ok(SeatOwner::None)) {
                return Ok(ThreadSeat::Unproven);
            }
            let binding = facts
                .pane_binding(request.thread_id, *seat)
                .await
                .inspect_err(|reason| {
                    tracing::warn!(%reason, "The pane record of a Codex TUI cannot be read");
                });
            let fits = binding.is_ok_and(|binding| {
                binding.is_none_or(|binding| fits_command_line(*seat, binding))
            });
            return Ok(if fits {
                ThreadSeat::Proven(*seat)
            } else {
                ThreadSeat::Unproven
            });
        }
        ([], Some(recorded)) => return Ok(ThreadSeat::Proven(recorded)),
        ([], None) if request.hook == SeatHook::Clear => {}
        _ => return Ok(ThreadSeat::Unproven),
    }

    let mut cleared = None;
    for (seat, _) in tuis {
        if facts.proves_clear(request.thread_id, seat).await? && cleared.replace(seat).is_some() {
            return Ok(ThreadSeat::Unproven);
        }
    }
    Ok(cleared.map_or(ThreadSeat::Unproven, ThreadSeat::Proven))
}

#[cfg(test)]
#[path = "codex_thread_seat/tests.rs"]
mod tests;
