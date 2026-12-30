//! When a prompt's answer brings the line with a one-time code. No row starts Codex, and no row
//! here reads a pane: the terminal host lists none.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use gobby_core::admission::{PeerClaimant, VerifiedSocketPeer};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::codex_window_code::{
    CodeOwner, HostWindows, LinkOutcome, LinkRefusal, WindowLimits, WindowLinker,
};
use gobby_daemon::native_seat_repair::{NativeSeatRepair, SystemProbe};
use gobby_daemon::run_terminal::{RunHost, RunHostControl};
use gobby_daemon::wake_host::TurnProbe;
use gobby_daemon::websocket::broker::BroadcastBroker;
use gobby_ingress::adapter_execution::{AdapterExecution, AdapterOutcome};
use gobby_ingress::sessions::seat_search::Seat;
use gobby_terminals::control::{ControlError, Inventory, Snapshot};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::super::lanes::webhooks::Observer;
use super::super::super::{
    Built, Delivery, ENVELOPE, EXTERNAL, HUB, Hub, PROJECT, Parts, Receipts, Recorder, SESSION,
    allow, binding, codex_port, prepared, run, uuid, with_receipts,
};
use super::{CodexDir, FIRST, SECOND, Thread, pane_holder, seed_thread, stored, thread_hook};

const LINE: &str = "Gobby is linking this window: ";

/// A terminal host without a pane.
struct NoPanes;

impl RunHost for NoPanes {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        Box::pin(async { Ok(Box::new(Self) as Box<dyn RunHostControl>) })
    }

    fn pid(&self) -> Option<u32> {
        None
    }
}

impl RunHostControl for NoPanes {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(async { Ok(Inventory::default()) })
    }

    fn snapshot<'a>(
        &'a mut self,
        _host_terminal_id: &'a str,
        _mode: &'a str,
        _max_bytes: usize,
        _max_lines: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        unreachable!("the host lists no pane")
    }

    fn kill_reporting<'a>(
        &'a mut self,
        _host_terminal_id: &'a str,
        _grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        unreachable!("a search kills nothing")
    }
}

impl HostWindows for NoPanes {
    fn windows(&self, _host_pid: u32) -> BoxFut<'_, Option<Vec<Seat>>> {
        Box::pin(async { Some(Vec::new()) })
    }
}

impl TurnProbe for NoPanes {
    fn turn_open(&self, _session: Uuid) -> BoxFut<'_, Option<bool>> {
        Box::pin(async { Some(false) })
    }
}

fn linker(hub: &Hub) -> Result<Arc<WindowLinker>> {
    let repair = NativeSeatRepair::new(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        Arc::new(|_| {}),
        Arc::new(SystemProbe),
    );
    Ok(Arc::new(WindowLinker::new(
        repair,
        Arc::new(NoPanes),
        Arc::new(NoPanes),
        Arc::new(NoPanes),
    )))
}

/// The answer to `delivery` from a fresh door over `windows`.
fn answer(
    hub: &Hub,
    windows: Option<&Arc<WindowLinker>>,
    delivery: &Delivery,
) -> Result<AdapterOutcome> {
    let built: Built = Arc::default();
    let parts = Parts {
        codex: Some(codex_port(&built)),
        windows: windows.cloned(),
        ..Parts::with(&Recorder::new(allow))
    };
    run(&binding(hub, parts), delivery)?.map_err(|error| anyhow!("the hook was refused: {error:?}"))
}

fn line(outcome: &AdapterOutcome) -> Option<String> {
    outcome.notice.as_ref().map(|notice| notice.0.line())
}

fn new_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    ensure_capability_signing_key(&hub.home)?;
    Ok(hub)
}

fn sql(hub: &Hub, statement: &str) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(statement)?;
    Ok(())
}

/// P1, P5 and the answer half of K1 (FAIL at RED: no line). The first prompt of a thread that no
/// window names brings one line. It holds a code and nothing else about the thread or a pane.
/// Neither the stored answer, the prepared receipt nor the hook's own event frame holds it.
#[test]
fn the_first_prompt_of_an_unlinked_thread_brings_a_code() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, other) = (codex.host()?, codex.tui(&SECOND)?);
    let hub = new_hub()?;
    seed_thread(&hub, &FIRST, host.cli, &other, &json!({}))?;
    let broker = BroadcastBroker::default();
    let built: Built = Arc::default();
    let receipts = Receipts::new(prepared);
    // A prompt is not among the hooks broadcast by default.
    let selected = (
        "hook_extensions.websocket.broadcast_events".to_owned(),
        json!(["user-prompt-submit"]),
    );
    let parts = Parts {
        codex: Some(codex_port(&built)),
        windows: Some(linker(&hub)?),
        broker: broker.clone(),
        config: ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([selected])),
        },
        ..with_receipts(&Recorder::new(allow), &receipts)
    };
    let door = binding(&hub, parts);
    let prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", host.cli, &json!({}));
    let prompt = prompt.envelope(ENVELOPE);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut observer = Observer::confined(&broker, 1, PROJECT, FIRST.session)?;
            let outcome = door
                .execute(prompt.admitted())
                .await
                .map_err(|error| anyhow!("the prompt was refused: {error:?}"))?;

            let line = line(&outcome).context("the prompt's answer brings no line")?;
            let code = line.strip_prefix(LINE).context("the line's own words")?;
            assert!(code.len() >= 20, "at least 80 random bits");
            assert!(code.bytes().all(|byte| byte.is_ascii_alphanumeric()));
            for private in [FIRST.id, FIRST.session, FIRST.pane, &hub.project_dir] {
                assert!(!line.contains(private));
            }
            let response = Value::Object(outcome.response.clone()).to_string();
            assert!(!response.contains(code), "the stored answer holds no code");
            let frames = observer.received(&broker).await?;
            assert_eq!(frames.len(), 1, "one hook, one frame");
            assert!(!frames[0].to_string().contains(code));
            let kept = receipts.seen();
            assert!(!kept.is_empty(), "the prompt prepares a receipt");
            assert!(!format!("{kept:?}").contains(code), "no receipt holds it");
            Ok(())
        })
}

/// P2 (PASS at RED, guard). No start brings a line: Codex has no window to draw it in yet.
#[test]
fn a_start_brings_no_line() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, other) = (codex.host()?, codex.tui(&SECOND)?);
    let hub = new_hub()?;
    seed_thread(&hub, &FIRST, host.cli, &other, &json!({}))?;
    let windows = linker(&hub)?;
    for source in ["startup", "resume", "clear", "fork"] {
        let mut start = thread_hook(&hub, &FIRST, "SessionStart", host.cli, &json!({}));
        start.input["source"] = json!(source);
        let outcome = answer(&hub, Some(&windows), &start)?;
        assert_eq!(line(&outcome), None, "{source}");
    }
    Ok(())
}

/// P3 (PASS at RED, guard). A thread whose window and pane are proven gets no line.
#[test]
fn a_thread_with_a_live_pane_gets_no_line() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
    let hub = new_hub()?;
    seed_thread(&hub, &FIRST, host.cli, &tui, &json!({}))?;
    let windows = linker(&hub)?;
    for hook_type in ["SessionStart", "UserPromptSubmit"] {
        let hook = thread_hook(&hub, &FIRST, hook_type, host.cli, &json!({}));
        let outcome = answer(&hub, Some(&windows), &hook)?;
        assert_eq!(line(&outcome), None, "{hook_type}");
    }
    assert_eq!(pane_holder(&hub, &FIRST)?.as_deref(), Some(FIRST.session));
    Ok(())
}

/// P4 and the dormancy row (PASS at RED, guards). A subagent's prompt gets no line, because its
/// answer is drawn in no window of its own. Without a configured terminal host nobody does.
#[test]
fn a_subagent_or_a_missing_host_gets_no_line() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, other) = (codex.host()?, codex.tui(&SECOND)?);
    let hub = new_hub()?;
    seed_thread(&hub, &FIRST, host.cli, &other, &json!({}))?;
    let windows = linker(&hub)?;
    let mut prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", host.cli, &json!({}));
    let outcome = answer(&hub, None, &prompt)?;
    assert_eq!(line(&outcome), None, "no terminal host");
    prompt.input["agent_id"] = json!("synthetic-subagent");
    let outcome = answer(&hub, Some(&windows), &prompt)?;
    assert_eq!(line(&outcome), None, "a subagent");
    Ok(())
}

/// P7 and R6 (FAIL at RED: no line). A window outside every pane is the thread's proven window,
/// but no pane is bound, so the thread still proves its pane by a code.
#[test]
fn a_proven_window_without_a_pane_still_brings_a_code() -> Result<()> {
    let codex = CodexDir::new()?;
    let host = codex.host()?;
    let socket = codex.socket();
    let outside = codex.launch(&["resume", "--remote", &socket, FIRST.id], None)?;
    let hub = new_hub()?;
    seed_thread(&hub, &FIRST, host.cli, &outside, &json!({}))?;
    let prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", host.cli, &json!({}));
    let outcome = answer(&hub, Some(&linker(&hub)?), &prompt)?;

    let recorded = stored(&hub, &FIRST)?.1;
    assert_eq!(recorded["parent_pid"], json!(outside.cli.pid));
    assert_eq!(pane_holder(&hub, &FIRST)?, None);
    let line = line(&outcome).context("the prompt's answer brings no line")?;
    assert!(line.starts_with(LINE));
    Ok(())
}

/// P8 (PASS at RED, guard). A window that runs its own hooks proves itself, and so does another
/// CLI. Neither needs a code.
#[test]
fn a_cli_with_its_own_hooks_gets_no_line() -> Result<()> {
    let codex = CodexDir::new()?;
    let tui = codex.launch(&["resume", "--no-daemon", FIRST.id], Some(FIRST.pane))?;
    let hub = new_hub()?;
    hub.session(FIRST.session, FIRST.id, HUB, "codex", PROJECT)?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    sql(
        &hub,
        "UPDATE sessions SET session_type = 'terminal', status = 'active'",
    )?;
    let windows = linker(&hub)?;

    let claimant = PeerClaimant::Cli {
        parent_pid: tui.cli.pid,
        cli_pid: tui.cli.pid,
        start: tui.cli.start(),
    };
    let own = VerifiedSocketPeer::new(super::super::HOOK_PID, tui.cli.start(), Some(claimant));
    let prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", tui.cli, &json!({}));
    let outcome = answer(&hub, Some(&windows), &prompt.peer(Some(own)))?;
    assert_eq!(line(&outcome), None, "a window with its own hooks");

    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "go on",
    });
    let claude = Delivery::claude("user-prompt-submit", EpochScope::Local, input).header(SESSION);
    let outcome = answer(&hub, Some(&windows), &claude)?;
    assert_eq!(line(&outcome), None, "another CLI");
    Ok(())
}

/// Rule 2 through the hook. The window resumed FIRST, but the record of its pane speaks against
/// it: bound to another thread since (R2), or younger than the window (R7). Then FIRST gets a
/// code and neither the window nor the pane (both FAIL at RED: bound). A record from before the
/// window started changes nothing (R4, guard).
#[test]
fn a_pane_record_against_the_window_brings_a_code() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
    let elsewhere = format!("last_bound_session_id = '{}'", SECOND.session);
    let cases = [
        (elsewhere.clone(), true),
        (format!("{elsewhere}, updated_at = now()"), false),
        ("created_at = now(), updated_at = now()".to_owned(), false),
    ];
    for (record, seated) in cases {
        let hub = new_hub()?;
        seed_thread(&hub, &FIRST, host.cli, &tui, &json!({}))?;
        sql(&hub, &format!("UPDATE terminals SET {record}"))?;
        let prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", host.cli, &json!({}));
        let outcome = answer(&hub, Some(&linker(&hub)?), &prompt)?;

        let window = stored(&hub, &FIRST)?.1["parent_pid"].clone();
        let holder = pane_holder(&hub, &FIRST)?;
        if seated {
            assert_eq!(window, json!(tui.cli.pid), "{record}");
            assert_eq!(holder.as_deref(), Some(FIRST.session), "{record}");
            assert_eq!(line(&outcome), None, "{record}");
        } else {
            assert_ne!(window, json!(tui.cli.pid), "{record}");
            assert_eq!(holder, None, "{record}");
            assert!(line(&outcome).is_some(), "{record}");
        }
    }
    Ok(())
}

fn owner(thread: &Thread, host_pid: u32) -> Result<CodeOwner> {
    Ok(CodeOwner {
        thread: thread.id.into(),
        session: uuid(thread.session)?,
        host_pid,
        submitted_at: chrono::Utc::now(),
    })
}

/// C1 and C2 through the hook (FAIL at RED: no line after the start). Three failed proofs stop
/// the line, and the thread's next start allows it again.
#[test]
fn a_start_allows_the_line_again() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, other) = (codex.host()?, codex.tui(&SECOND)?);
    let hub = new_hub()?;
    seed_thread(&hub, &FIRST, host.cli, &other, &json!({}))?;
    let windows = linker(&hub)?;
    let limits = WindowLimits {
        search: Duration::from_millis(20),
        ..WindowLimits::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for _ in 0..3 {
        let code = windows.codes.issue(owner(&FIRST, host.cli.pid)?, &limits);
        let code = code.context("a code before the third failure")?;
        let outcome = runtime.block_on(windows.link(&code, &limits));
        assert_eq!(outcome, LinkOutcome::Refused(LinkRefusal::NoPane));
    }
    let prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", host.cli, &json!({}));
    assert_eq!(line(&answer(&hub, Some(&windows), &prompt)?), None);
    let start = thread_hook(&hub, &FIRST, "SessionStart", host.cli, &json!({}));
    assert_eq!(line(&answer(&hub, Some(&windows), &start)?), None);
    let again = line(&answer(&hub, Some(&windows), &prompt)?);
    assert!(again.is_some(), "a line after the start");
    Ok(())
}

/// M3 through the hook (FAIL at RED: every session has a later hook). Each hook of a thread is
/// noted for that thread alone.
#[test]
fn each_hook_is_noted_for_its_own_thread() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, other) = (codex.host()?, codex.tui(&SECOND)?);
    let hub = new_hub()?;
    seed_thread(&hub, &FIRST, host.cli, &other, &json!({}))?;
    let windows = linker(&hub)?;
    let before = tokio::time::Instant::now();
    let prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", host.cli, &json!({}));
    answer(&hub, Some(&windows), &prompt)?;
    assert!(windows.codes.hook_since(uuid(FIRST.session)?, before));
    assert!(!windows.codes.hook_since(uuid(SECOND.session)?, before));
    Ok(())
}

/// M3 without a readable session (FAIL at RED: the code stays open). The hook may be one of the
/// pane's holder, so it ends every open code. A hook whose session is read ends none of another
/// thread.
#[test]
fn a_hook_whose_session_cannot_be_read_voids_the_open_codes() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, other) = (codex.host()?, codex.tui(&SECOND)?);
    let hub = new_hub()?;
    seed_thread(&hub, &FIRST, host.cli, &other, &json!({}))?;
    let windows = linker(&hub)?;
    let limits = WindowLimits::default();
    let open = || {
        let code = windows.codes.issue(owner(&SECOND, host.cli.pid)?, &limits);
        code.context("a code for the other thread")
    };
    let prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", host.cli, &json!({}));
    let code = open()?;
    answer(&hub, Some(&windows), &prompt)?;
    assert!(windows.codes.spend(&code), "a read session ends no code");

    let code = open()?;
    sql(&hub, "ALTER TABLE sessions RENAME TO sessions_away")?;
    // Without its sessions the hub refuses or fails the hook itself; only the code matters here.
    let _ = answer(&hub, Some(&windows), &prompt);
    assert!(!windows.codes.spend(&code), "the code is void");
    Ok(())
}
