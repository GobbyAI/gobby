//! Rows T7, T8 and T11 of plan 5147/5148: through the production door, a SessionEnd from outside
//! a terminal seat whose recorded CLI still runs is acknowledged and ends nothing, as Python's
//! `session_end_targets_live_cli` answers (hooks/agent_run_ingress.py). The seat is a real child
//! process of this test.

use std::process::{Child, Command};

use anyhow::{Context, Result, anyhow};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::table;
use gobby_workflows::event::HookResponse;
use serde_json::{Value, json};

use super::{
    Delivery, EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, SESSION, allow, binding,
    claude_render_for, run,
};

/// A running seat CLI, ended and reaped on drop.
struct Seat {
    child: Child,
    pid: u32,
    started: f64,
}

impl Seat {
    fn spawn() -> Result<Self> {
        let child = Command::new("sleep").arg("60").spawn()?;
        let pid = child.id();
        let started = table::start_time(pid).context("the seat's start time")?;
        Ok(Self {
            child,
            pid,
            started,
        })
    }

    fn context(&self) -> Value {
        json!({"parent_pid": self.pid, "parent_create_time": self.started})
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A hub whose `SESSION` is an active terminal seat recorded as `seat`.
fn seat_hub(seat: &Seat) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET status = 'active', session_type = 'terminal',
             terminal_context = $1::text::jsonb
         WHERE id = $2::text::uuid",
        &[&seat.context().to_string(), &SESSION],
    )?;
    Ok(hub)
}

/// The stored status and terminal context of `SESSION`.
fn stored(hub: &Hub) -> Result<(String, Value)> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT status, terminal_context FROM sessions WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

/// A SessionEnd for `SESSION` whose body names `sender` as the process that sent it.
fn end_from(hub: &Hub, sender: Value) -> Delivery {
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionEnd",
        "reason": "other",
        "terminal_context": sender,
    });
    Delivery::claude("session-end", EpochScope::Local, input).header(SESSION)
}

/// This test process, which is not inside the seat.
fn outsider() -> Result<Value> {
    let pid = std::process::id();
    let started = table::start_time(pid).ok_or_else(|| anyhow!("no start time"))?;
    Ok(json!({"parent_pid": pid, "parent_create_time": started}))
}

/// T7 (FAIL at RED: the end reaches the rule pass and its handler). A SessionEnd from outside a
/// seat whose CLI still runs is acknowledged, runs no rule pass, and leaves the row as it was.
#[test]
fn t7_an_end_from_outside_a_live_seat_never_reaches_the_handler() -> Result<()> {
    let seat = Seat::spawn()?;
    let hub = seat_hub(&seat)?;
    let before = stored(&hub)?;
    let pass = Recorder::new(allow);

    let ended = run(
        &binding(&hub, Parts::with(&pass)),
        &end_from(&hub, outsider()?),
    )?
    .map_err(|error| anyhow!("door refused: {error:?}"))?;

    assert_eq!(pass.seen(), None, "no rule pass runs");
    assert_eq!(
        ended.response,
        claude_render_for("session-end", HookResponse::default()),
        "the end is acknowledged"
    );
    assert_eq!(stored(&hub)?, before, "the seat's row is unchanged");
    Ok(())
}

#[test]
fn native_session_end_queued_by_an_older_cli_preserves_the_live_seat() -> Result<()> {
    let seat = Seat::spawn()?;
    let hub = seat_hub(&seat)?;
    let before = stored(&hub)?;
    let pass = Recorder::new(allow);
    let execution = binding(&hub, Parts::with(&pass));
    let mut delivery = end_from(&hub, outsider()?).admitted();
    delivery.replayed = true;
    delivery.envelope.enqueued_at = Some("2026-12-19T12:00:00Z".into());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let outcome = runtime
        .block_on(execution.replay(delivery))
        .map_err(|error| anyhow!("old queued end refused: {error:?}"))?;
    assert!(pass.seen().is_none());
    assert_eq!(
        outcome.response,
        claude_render_for("session-end", HookResponse::default())
    );
    assert_eq!(stored(&hub)?, before);
    Ok(())
}

/// T8 (guard). The seat's own CLI ending it gets past the check to the rule pass.
#[test]
fn t8_an_end_from_inside_the_seat_reaches_the_handler() -> Result<()> {
    let seat = Seat::spawn()?;
    let hub = seat_hub(&seat)?;
    let pass = Recorder::new(allow);

    // Only the pass matters here: the session-end lane's own rows cover what it answers.
    let _ = run(
        &binding(&hub, Parts::with(&pass)),
        &end_from(&hub, seat.context()),
    )?;

    assert!(pass.seen().is_some(), "the seat's own end passes the check");
    Ok(())
}

/// T11 (FAIL at RED: nothing checks a live seat yet, so the rule pass runs). A keyed SessionEnd
/// whose kernel-proven CLI is outside the seat cannot borrow the seat's pid from its body: the
/// claim stamps the proven pid over it (gingress sessions/claim_hook.rs), so the live-seat check
/// sees this process, no rule pass runs and the seat's row is unchanged.
#[test]
fn t11_a_keyed_end_cannot_borrow_the_seats_pid() -> Result<()> {
    let seat = Seat::spawn()?;
    let hub = seat_hub(&seat)?;
    let before = stored(&hub)?;
    let own = std::process::id();
    let own_start = table::start_time(own).ok_or_else(|| anyhow!("no start time"))?;
    let start = ProcessStart::from_unix_micros((own_start * 1_000_000.0) as i64);
    let peer = VerifiedSocketPeer::new(
        own,
        start,
        Some(PeerClaimant::Cli {
            parent_pid: own,
            cli_pid: own,
            start,
        }),
    );
    let pass = Recorder::new(allow);

    let ended = run(
        &binding(&hub, Parts::with(&pass)),
        &end_from(&hub, seat.context()).hub_key().peer(Some(peer)),
    )?;

    assert_eq!(pass.seen(), None, "no rule pass runs: {ended:?}");
    assert_eq!(stored(&hub)?, before, "the seat's row is unchanged");
    Ok(())
}
