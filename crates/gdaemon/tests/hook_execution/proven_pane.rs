//! Rows of plan 5378/5379: through the production door, a terminal session that is live but has
//! no pane gets the pane its row stores only when the delivery's own peer is proven to sit in it.
//! Python binds the stored terminal id with no such proof
//! (src/gobby/storage/sessions/_terminal_revival.py), a recorded difference. Shells and CLIs are
//! real processes on pseudo-terminals.

#![cfg(unix)]

use std::io::{self, BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::process_birth_identity;
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use serde_json::{Value, json};

use super::claims;
use super::{
    Built, Delivery, EXTERNAL, HUB, Hub, NODE, PROJECT, Parts, Recorder, SESSION, allow, binding,
    codex_port, hub_tool_call, node, run, uuid,
};

#[path = "proven_pane/inherited.rs"]
mod inherited;

const PANE: &str = "71717171-2222-4333-8444-555555555555";
const OTHER_SESSION: &str = "72727272-2222-4333-8444-555555555555";
const OTHER_EXTERNAL: &str = "claude-external-2";
const HOOK_PID: u32 = 918_273_645;

/// A live process as the kernel names it.
#[derive(Clone, Copy)]
pub(super) struct Cli {
    pub(super) pid: u32,
    pub(super) birth: f64,
}

impl Cli {
    fn of(pid: u32) -> Result<Self> {
        let birth = process_birth_identity(pid)
            .context("the fixture process has a birth")?
            .created_at;
        Ok(Self { pid, birth })
    }

    pub(super) fn start(self) -> ProcessStart {
        ProcessStart::from_unix_micros((self.birth * 1_000_000.0).round() as i64)
    }

    /// The hook process this CLI started.
    fn peer(self) -> VerifiedSocketPeer {
        let claimant = PeerClaimant::Cli {
            parent_pid: self.pid,
            cli_pid: self.pid,
            start: self.start(),
        };
        VerifiedSocketPeer::new(HOOK_PID, self.start(), Some(claimant))
    }

    /// The terminal context of a row that records this CLI in `PANE`, its birth as ingress
    /// records it.
    fn context(self) -> Value {
        json!({
            "parent_pid": self.pid,
            "parent_create_time": self.birth,
            "gobby_terminal_id": PANE,
        })
    }
}

/// A shell that leads its own session, with two CLIs on the shell's controlling terminal.
pub(super) struct Shell {
    group: Group,
    _controller: Option<OwnedFd>,
    stamp: f64,
    pub(super) cli: Cli,
    nested: Cli,
}

impl Shell {
    /// `with_tty` gives the session a controlling terminal of its own.
    fn spawn(with_tty: bool) -> Result<Self> {
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "/bin/sleep 120 & echo $!; /bin/sleep 120 & echo $!; wait",
        ]);
        Self::launch(command, with_tty)
    }

    /// Starts the shell `command`, which prints the pid of its CLI, then that of a second process.
    pub(super) fn launch(mut command: Command, with_tty: bool) -> Result<Self> {
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        let controller = if with_tty {
            let (master, slave) = open_pty()?;
            command.stdin(Stdio::from(slave));
            Some(master)
        } else {
            command.stdin(Stdio::null());
            None
        };
        // SAFETY: the child only sets its session and controlling terminal; neither call
        // accesses the parent's memory or locks.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if with_tty && libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut group = Group(command.spawn()?);
        let stamp = chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0;
        let mut pids = BufReader::new(group.0.stdout.take().context("the shell's output")?).lines();
        let mut next =
            || -> Result<Cli> { Cli::of(pids.next().context("the shell names a CLI")??.parse()?) };
        let (cli, nested) = (next()?, next()?);
        Ok(Self {
            group,
            _controller: controller,
            stamp,
            cli,
            nested,
        })
    }
}

/// The shell's process group, ended and reaped on drop.
struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        if let Ok(group) = i32::try_from(self.0.id()) {
            // SAFETY: the shell leads this group and is not reaped yet, so the id is still its own.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        let _ = self.0.wait();
    }
}

fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: the descriptors are output parameters and the optional pointers may be null.
    let opened = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if opened < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty succeeded and both file descriptors are newly owned.
    let pair = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&pair.0, &pair.1] {
        // SAFETY: fd is live and the flag argument matches F_SETFD.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(pair)
}

/// A hub whose `SESSION` is a terminal row of `source` with `status` and `context`, and whose
/// live terminal `PANE` runs `shell` and is bound to `holder`.
fn pane_hub(
    source: &str,
    status: &str,
    context: &Value,
    shell: &Shell,
    holder: Option<&str>,
) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    seat(&hub, (SESSION, EXTERNAL), source, status, context)?;
    if holder == Some(OTHER_SESSION) {
        other_row(&hub, shell.nested)?;
    }
    live_pane(&hub, PANE, shell, holder)?;
    Ok(hub)
}

/// A live native terminal `id` that runs `shell` and is bound to `holder`. Its row is older than
/// what runs in it, as a real pane's is.
pub(super) fn live_pane(hub: &Hub, id: &str, shell: &Shell, holder: Option<&str>) -> Result<()> {
    let process = json!({"pgid": shell.group.0.id(), "start_time": shell.stamp}).to_string();
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id,
                                session_id, last_bound_session_id, locator, locator_key,
                                host_epoch, process, created_at, updated_at)
         VALUES ($1::text::uuid, 'native', 'gobby', 'live', $1::text, $2::text::uuid,
                 $3::text::uuid, $4::text::uuid, $4::text::uuid, '{}', $1::text,
                 'fixture-epoch', $5::text::jsonb, now() - interval '1 hour',
                 now() - interval '1 hour')",
        &[&id, &HUB, &PROJECT, &holder, &process],
    )?;
    Ok(())
}

fn seat(
    hub: &Hub,
    (id, external): (&str, &str),
    source: &str,
    status: &str,
    context: &Value,
) -> Result<()> {
    hub.session(id, external, HUB, source, PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET session_type = 'terminal', status = $1,
             terminal_context = $2::text::jsonb
         WHERE id = $3::text::uuid",
        &[&status, &context.to_string(), &id],
    )?;
    Ok(())
}

/// A second live terminal row, recorded as run by `cli`.
fn other_row(hub: &Hub, cli: Cli) -> Result<()> {
    seat(
        hub,
        (OTHER_SESSION, OTHER_EXTERNAL),
        "claude",
        "active",
        &cli.context(),
    )
}

/// The status and terminal context of `SESSION`.
fn stored(hub: &Hub) -> Result<(String, Value)> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT status, terminal_context FROM sessions WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok((row.get(0), row.get(1)))
}

/// The session `PANE` is bound to, and when the terminal row last changed.
fn pane(hub: &Hub) -> Result<(Option<String>, String)> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT session_id::text, updated_at::text FROM terminals WHERE id = $1::text::uuid",
        &[&PANE],
    )?;
    Ok((row.get(0), row.get(1)))
}

fn assert_pane(hub: &Hub, status: &str, holder: Option<&str>) -> Result<()> {
    assert_eq!(stored(hub)?.0, status, "the session's status");
    assert_eq!(pane(hub)?.0.as_deref(), holder, "the pane's session");
    Ok(())
}

/// A tool hook of `SESSION` from `peer`, sent with the session's own token.
fn token_hook(hub: &Hub, peer: Option<VerifiedSocketPeer>) -> Delivery {
    let mut delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .peer(peer);
    delivery.agent = Some(claims(SESSION, HUB));
    delivery
}

/// The same hook sent with the hub's API key, which claims its session.
fn key_hook(hub: &Hub, cli: Cli) -> Delivery {
    Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .hub_key()
    .peer(Some(cli.peer()))
}

/// Runs `delivery`, which the door admits.
fn deliver(hub: &Hub, delivery: &Delivery) -> Result<()> {
    let pass = Recorder::new(allow);
    let built: Built = Arc::default();
    let door = binding(
        hub,
        Parts {
            codex: Some(codex_port(&built)),
            ..Parts::with(&pass)
        },
    );
    run(&door, delivery)?.map_err(|error| anyhow!("door refused: {error:?}"))?;
    Ok(())
}

/// Runs `delivery`, which the claim refuses with `code`.
fn refused(hub: &Hub, delivery: &Delivery, code: &'static str) -> Result<()> {
    let pass = Recorder::new(allow);
    assert_eq!(
        run(&binding(hub, Parts::with(&pass)), delivery)?,
        Err(AdapterExecutionError::Forbidden { code })
    );
    Ok(())
}

/// P1 (FAIL at RED: the pane stays unbound). A hook that revives its session binds the pane its
/// CLI is proven to sit in. The positive control of every token row below.
#[test]
fn p1_a_reviving_hook_binds_its_proven_pane() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "expired", &shell.cli.context(), &shell, None)?;

    deliver(&hub, &token_hook(&hub, Some(shell.cli.peer())))?;

    assert_pane(&hub, "active", Some(SESSION))
}

/// P2 (FAIL at RED: 403 `session_startup_unpinned`). A machine-key hook from the CLI an expired
/// row records brings the row back (session_claimant.py:388-400) and binds its pane. The positive
/// control of every machine-key row below.
#[test]
fn p2_the_owning_clis_key_hook_revives_and_binds() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "expired", &shell.cli.context(), &shell, None)?;

    deliver(&hub, &key_hook(&hub, shell.cli))?;

    assert_pane(&hub, "active", Some(SESSION))
}

/// P3 (FAIL at RED: the same 403). The owning CLI's claim ignores the 24-hour horizon
/// (_terminal_revival.py:81-91).
#[test]
fn p3_the_owning_cli_revives_past_the_horizon() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "expired", &shell.cli.context(), &shell, None)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET updated_at = now() - interval '25 hours' WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;

    deliver(&hub, &key_hook(&hub, shell.cli))?;

    assert_pane(&hub, "active", Some(SESSION))
}

/// P4 (FAIL at RED: the pane stays unbound). A revival with no peer, by the call the transcript
/// processor makes, binds nothing; the CLI's next live hook binds.
#[test]
fn p4_the_next_live_hook_binds_a_row_the_processor_revived() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "expired", &shell.cli.context(), &shell, None)?;
    let sink: StatusSink = Arc::new(|_| {});
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime
        .block_on(
            HookRows::new(&hub.pool, &sink, None, uuid(HUB)?)
                .revive_expired_terminal_session(uuid(SESSION)?, None),
        )
        .map_err(|error| anyhow!("the revival failed: {error:?}"))?;
    assert_pane(&hub, "active", None)?;

    deliver(&hub, &token_hook(&hub, Some(shell.cli.peer())))?;

    assert_pane(&hub, "active", Some(SESSION))
}

/// P5 (FAIL at RED: the pane stays unbound). An active row without a pane is bound though no hook
/// revived it.
#[test]
fn p5_a_live_hook_binds_an_active_row_without_a_pane() -> Result<()> {
    assert_eq!(bound_from("active")?.as_deref(), Some(SESSION));
    Ok(())
}

/// P5, paused (FAIL at RED: the pane stays unbound). Every status that may own a terminal counts.
#[test]
fn p5_a_live_hook_binds_a_paused_row_without_a_pane() -> Result<()> {
    assert_eq!(bound_from("paused")?.as_deref(), Some(SESSION));
    Ok(())
}

/// The session the pane is bound to after a live hook of a `status` row without a pane.
fn bound_from(status: &str) -> Result<Option<String>> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", status, &shell.cli.context(), &shell, None)?;

    deliver(&hub, &token_hook(&hub, Some(shell.cli.peer())))?;

    Ok(pane(&hub)?.0)
}

/// L1 (FAIL at RED: the pane keeps its session). A revived row releases a pane its CLI is proven
/// not to be in: both terminals are readable and differ.
#[test]
fn l1_a_revived_row_releases_a_pane_its_cli_is_not_in() -> Result<()> {
    let (shell, elsewhere) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let context = elsewhere.cli.context();
    let hub = pane_hub("claude", "expired", &context, &shell, Some(SESSION))?;

    deliver(&hub, &token_hook(&hub, Some(elsewhere.cli.peer())))?;

    assert_pane(&hub, "active", None)
}

/// L2 (PASS at RED). A CLI with no controlling terminal proves nothing about where it sits, so
/// the pane keeps its session. L1 is the control.
#[test]
fn l2_an_unavailable_proof_keeps_the_held_pane() -> Result<()> {
    let (shell, detached) = (Shell::spawn(true)?, Shell::spawn(false)?);
    let context = detached.cli.context();
    let hub = pane_hub("claude", "expired", &context, &shell, Some(SESSION))?;

    deliver(&hub, &token_hook(&hub, Some(detached.cli.peer())))?;

    assert_pane(&hub, "active", Some(SESSION))
}

/// L3 (PASS at RED). A revived row keeps the pane its CLI is in.
#[test]
fn l3_a_revived_row_keeps_its_own_pane() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub(
        "claude",
        "expired",
        &shell.cli.context(),
        &shell,
        Some(SESSION),
    )?;

    deliver(&hub, &token_hook(&hub, Some(shell.cli.peer())))?;

    assert_pane(&hub, "active", Some(SESSION))
}

/// N1 (PASS at RED). The stored terminal id now names a pane on another terminal, with no holder:
/// the session comes back and binds nothing.
#[test]
fn n1_a_stored_id_of_another_clis_pane_binds_nothing() -> Result<()> {
    let (shell, elsewhere) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let hub = pane_hub("claude", "expired", &elsewhere.cli.context(), &shell, None)?;

    deliver(&hub, &token_hook(&hub, Some(elsewhere.cli.peer())))?;

    assert_pane(&hub, "active", None)
}

/// N2 (PASS at RED). A pane whose live holder's CLI runs is never taken, even by a CLI in it.
#[test]
fn n2_a_live_holder_keeps_its_pane() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub(
        "claude",
        "expired",
        &shell.cli.context(),
        &shell,
        Some(OTHER_SESSION),
    )?;

    deliver(&hub, &token_hook(&hub, Some(shell.cli.peer())))?;

    assert_pane(&hub, "active", Some(OTHER_SESSION))
}

/// N3 (PASS at RED). A hook without a kernel-proven peer revives and binds nothing, and the row
/// keeps the terminal id for a later proof.
#[test]
fn n3_a_hook_without_a_peer_binds_nothing() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "expired", &shell.cli.context(), &shell, None)?;

    deliver(&hub, &token_hook(&hub, None))?;

    assert_eq!(stored(&hub)?.1["gobby_terminal_id"], json!(PANE));
    assert_pane(&hub, "active", None)
}

/// N4 (PASS at RED). The row records the live CLI in the pane, but another live CLI sent the hook.
#[test]
fn n4_a_peer_the_row_does_not_record_binds_nothing() -> Result<()> {
    let (shell, elsewhere) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let hub = pane_hub("claude", "expired", &shell.cli.context(), &shell, None)?;

    deliver(&hub, &token_hook(&hub, Some(elsewhere.cli.peer())))?;

    assert_eq!(stored(&hub)?.1["parent_pid"], json!(shell.cli.pid));
    assert_pane(&hub, "active", None)
}

/// N4b. A token holder's body names another live CLI and that CLI's pane. The attested peer
/// proves nothing about that pane, so the backfill does not store it and nothing is bound.
#[test]
fn n4b_a_body_that_names_another_clis_pane_binds_nothing() -> Result<()> {
    let (shell, attacker) = (Shell::spawn(true)?, Shell::spawn(true)?);
    let mut own = attacker.cli.context();
    own["gobby_terminal_id"] = Value::Null;
    let hub = pane_hub("claude", "expired", &own, &shell, None)?;
    let mut input = hub_tool_call(&hub.project_dir);
    input["terminal_context"] = json!({"parent_pid": shell.cli.pid, "gobby_terminal_id": PANE});
    let mut delivery = Delivery::claude("pre-tool-use", EpochScope::Local, input)
        .header(SESSION)
        .peer(Some(attacker.cli.peer()));
    delivery.agent = Some(claims(SESSION, HUB));

    deliver(&hub, &delivery)?;

    let context = stored(&hub)?.1;
    assert_eq!(context["parent_pid"], json!(shell.cli.pid), "backfilled");
    assert_eq!(context["gobby_terminal_id"], Value::Null, "unproven");
    assert_pane(&hub, "active", None)
}

/// N5 (PASS at RED). A shared Codex worker's thread comes back without a pane: the worker is no
/// CLI in a terminal.
#[test]
fn n5_a_shared_codex_worker_binds_nothing() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let context = json!({"gobby_terminal_id": PANE});
    let hub = pane_hub("codex", "expired", &context, &shell, None)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time)
         VALUES ($1, $2, $3, $4)",
        &[
            &HUB,
            &EXTERNAL,
            &i32::try_from(shell.cli.pid)?,
            &shell.cli.birth,
        ],
    )?;
    let worker = PeerClaimant::SharedHost {
        parent_pid: shell.cli.pid,
        start: shell.cli.start(),
    };
    let delivery = Delivery::claude(
        "PreToolUse",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .source("codex")
    .header(SESSION)
    .hub_key()
    .peer(Some(VerifiedSocketPeer::new(
        HOOK_PID,
        shell.cli.start(),
        Some(worker),
    )));

    deliver(&hub, &delivery)?;

    assert_pane(&hub, "active", None)
}

/// N6 (PASS at RED). A node's hook changes neither the hub's row nor its pane.
#[test]
fn n6_a_node_hook_changes_nothing_on_the_hub() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "active", &shell.cli.context(), &shell, None)?;
    let before = (stored(&hub)?, pane(&hub)?);
    let mut input = hub_tool_call("/srv/node-app");
    input["machine_id"] = json!(NODE);
    input["terminal_context"] = shell.cli.context();
    let delivery = Delivery::claude("pre-tool-use", node()?, input)
        .header(SESSION)
        .peer(Some(shell.cli.peer()));

    refused(&hub, &delivery, "claimant_unverified")?;

    assert_eq!((stored(&hub)?, pane(&hub)?), before);
    Ok(())
}

/// N7 (PASS at RED). An ordinary hook of a session that has its pane does not write the terminal.
#[test]
fn n7_a_bound_session_is_left_alone() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub(
        "claude",
        "active",
        &shell.cli.context(),
        &shell,
        Some(SESSION),
    )?;
    let before = pane(&hub)?;

    deliver(&hub, &token_hook(&hub, Some(shell.cli.peer())))?;

    assert_eq!(pane(&hub)?, before);
    Ok(())
}

/// N8 (PASS at RED). A CLI that moved on to another live row brings the old one back no more.
#[test]
fn n8_a_cli_that_moved_on_revives_nothing() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let hub = pane_hub("claude", "expired", &shell.cli.context(), &shell, None)?;
    other_row(&hub, shell.cli)?;

    refused(&hub, &key_hook(&hub, shell.cli), "session_startup_unpinned")?;

    assert_pane(&hub, "expired", None)
}

/// N9 (PASS at RED). A recorded pid that another process now has is not the owner.
#[test]
fn n9_a_reused_pid_revives_nothing() -> Result<()> {
    let shell = Shell::spawn(true)?;
    let mut context = shell.cli.context();
    context["parent_create_time"] = json!(shell.cli.birth - 100.0);
    let hub = pane_hub("claude", "expired", &context, &shell, None)?;

    refused(&hub, &key_hook(&hub, shell.cli), "session_startup_unpinned")?;

    assert_pane(&hub, "expired", None)
}
